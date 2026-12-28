//! Connections to the other PCs: listening, discovery, pairing, and one session per PC.
//!
//! All PCs that share a key form a group, and every pair of them connects directly.

use crate::net::{self, Client, Conn, Hello, Key, Msg, Role};
use crate::settings::{self, Settings};
use crate::{clipboard, files, guard, input, log, together, update};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

// First byte of every TCP connection.
const SESSION: u8 = 0;
const PAIRING: u8 = 1;

const BEACON: &[u8] = b"GLIDE-HERE";
const BEACON_REPLY: &[u8] = b"GLIDE-ALSO";
const INVITE_QUERY: &[u8] = b"GLIDE-PAIR?";
const INVITE_REPLY: &[u8] = b"GLIDE-PAIR!";
const BEACON_EVERY: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const INVITE_LIFETIME: Duration = Duration::from_secs(300);
/// Guesses allowed per code. With six digits an attacker has a 3 in 1,000,000 chance.
const INVITE_TRIES: u32 = 3;

struct Peer {
    tx: Sender<Msg>,
    client: Arc<Mutex<Client>>,
    streams: [TcpStream; 3],
    /// Name of the PC that opened the session.
    dialed_by: String,
    session: u64,
}

static PEERS: Mutex<BTreeMap<String, Peer>> = Mutex::new(BTreeMap::new());
static KEY: RwLock<Key> = RwLock::new([0; 32]);
static DIALING: Mutex<BTreeSet<SocketAddr>> = Mutex::new(BTreeSet::new());
/// Which PC answered at a manually entered address, so it is not dialed while connected.
static ANSWERED: Mutex<BTreeMap<SocketAddr, String>> = Mutex::new(BTreeMap::new());

struct Invite {
    code: String,
    tries: u32,
    expires: Instant,
}
static INVITE: Mutex<Option<Invite>> = Mutex::new(None);

/// Names end up in the settings file and in lists there, so they must not break its format.
fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 200 && !name.contains(|c: char| c.is_control() || c == ',' || c == '=')
}

fn bad(text: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Other, text.into())
}

// ---- what the rest of the program uses ----

pub fn peers() -> Vec<String> {
    PEERS.lock().unwrap().keys().cloned().collect()
}

pub fn connected(peer: &str) -> bool {
    PEERS.lock().unwrap().contains_key(peer)
}

pub fn send(peer: &str, msg: Msg) {
    if let Some(peer) = PEERS.lock().unwrap().get(peer) {
        let _ = peer.tx.send(msg);
    }
}

pub fn broadcast(msg: Msg) {
    for peer in PEERS.lock().unwrap().values() {
        let _ = peer.tx.send(msg.clone());
    }
}

/// File channel to a PC. Lock it only for one request at a time.
pub fn client(peer: &str) -> Option<Arc<Mutex<Client>>> {
    PEERS.lock().unwrap().get(peer).map(|p| p.client.clone())
}

pub fn address(peer: &str) -> Option<IpAddr> {
    PEERS.lock().unwrap().get(peer)?.streams[0].peer_addr().ok().map(|a| a.ip())
}

fn disconnect_all() {
    for peer in PEERS.lock().unwrap().values() {
        for stream in &peer.streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

// ---- key ----

fn key_path() -> PathBuf {
    settings::dir().join("glide.key")
}

pub fn parse_key(text: &str) -> Option<Key> {
    let text = text.trim();
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(key)
}

pub fn key_text(key: &Key) -> String {
    crate::signing::hex(key)
}

fn store_key(key: Key) -> io::Result<()> {
    let text = key_text(&key);
    let temporary = settings::dir().join("key.tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, key_path())?;
    *KEY.write().unwrap() = key;
    Ok(())
}

/// Loads this group's key, or starts a new group on first use.
fn load_key() -> io::Result<()> {
    match std::fs::read_to_string(key_path()) {
        Ok(text) => {
            *KEY.write().unwrap() = parse_key(&text).ok_or_else(|| bad("glide.key is damaged. Delete it and pair again."))?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut key: Key = [0; 32];
            getrandom::getrandom(&mut key)?;
            store_key(key)
        }
        Err(e) => Err(e),
    }
}

pub fn key() -> Key {
    *KEY.read().unwrap()
}

/// Lets members of the group recognise each other's beacons without revealing the key.
fn group_tag(key: &Key) -> [u8; 8] {
    let hash = Sha256::new().chain_update(b"glide discovery").chain_update(key).finalize();
    hash[..8].try_into().unwrap()
}

// ---- starting up ----

pub fn start() -> io::Result<()> {
    load_key()?;
    let port = settings::get().port.0 as u16;
    let listener = TcpListener::bind(("0.0.0.0", port)).map_err(|e| bad(format!("port {port} cannot be used: {e}")))?;
    let (tx, rx) = channel();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            // One thread each, so a stalled handshake cannot block the others.
            thread::spawn(move || {
                let from = stream.peer_addr().map_or("unknown".into(), |a| a.to_string());
                if let Err(e) = accept(stream, tx) {
                    log!("rejected a connection from {from}: {e}");
                }
            });
        }
    });
    thread::spawn(move || assemble(rx));
    match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(socket) => {
            thread::spawn(move || listen_for_beacons(socket));
        }
        Err(e) => log!("discovery is off: {e}"),
    }
    thread::spawn(move || loop {
        if settings::get().discovery {
            shout(&beacon(BEACON), port);
        }
        for address in &settings::get().addresses {
            dial_address(address, port);
        }
        thread::sleep(BEACON_EVERY);
    });
    Ok(())
}

fn accept(mut stream: TcpStream, tx: Sender<(Conn, Hello)>) -> io::Result<()> {
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    let mut kind = [0u8; 1];
    stream.read_exact(&mut kind)?;
    match kind[0] {
        SESSION => {
            let from = SocketAddr::new(stream.peer_addr()?.ip(), settings::get().port.0 as u16);
            let accepted = net::accept(stream, &key(), &settings::my_name());
            // Also after a version mismatch, which is when an update is needed most.
            let (conn, hello) = accepted.inspect_err(|e| if e.to_string() == net::OTHER_VERSION { update::consider(from, key()) })?;
            update::consider(from, key());
            if !valid_name(&hello.name) || hello.name == settings::my_name() {
                return Err(bad("the other PC has an unusable name, or the same name as this one"));
            }
            let _ = tx.send((conn, hello));
            Ok(())
        }
        PAIRING => welcome_new_pc(stream),
        update::UPDATE => update::serve(stream, &key()),
        _ => Err(bad("not a Glide connection")),
    }
}

/// Collects the three connections of each incoming session.
fn assemble(rx: Receiver<(Conn, Hello)>) {
    let mut waiting: HashMap<(String, u64), (Instant, Vec<(Role, Conn)>)> = HashMap::new();
    for (conn, hello) in rx {
        waiting.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(20));
        let id = (hello.name.clone(), hello.session);
        let parts = &mut waiting.entry(id.clone()).or_insert_with(|| (Instant::now(), Vec::new())).1;
        parts.retain(|(role, _)| *role != hello.role);
        parts.push((hello.role, conn));
        if parts.len() == 3 {
            let (_, mut parts) = waiting.remove(&id).unwrap();
            let mut take = |role| parts.swap_remove(parts.iter().position(|(r, _)| *r == role).unwrap()).1;
            let conns = [take(Role::Control), take(Role::ListenerRequests), take(Role::ConnectorRequests)];
            thread::spawn(move || report(session(hello.name.clone(), hello.name, hello.session, conns)));
        }
    }
}

fn report(result: io::Result<()>) {
    if let Err(e) = result {
        log!("session failed: {e}");
    }
}

fn dial_address(address: &str, port: u16) {
    let target = if address.contains(':') { address.to_string() } else { format!("{address}:{port}") };
    match target.to_socket_addrs().map(|mut a| a.find(SocketAddr::is_ipv4)) {
        Ok(Some(addr)) => dial(addr),
        _ => log!("cannot find {address}"),
    }
}

/// Connects in the background unless that PC is already connected or being dialed.
fn dial(addr: SocketAddr) {
    if ANSWERED.lock().unwrap().get(&addr).is_some_and(|name| connected(name)) || !DIALING.lock().unwrap().insert(addr) {
        return;
    }
    thread::spawn(move || {
        let result = open_session(addr);
        if result.as_ref().map_or_else(|e| e.to_string() == net::OTHER_VERSION, |_| true) {
            update::consider(addr, key());
        }
        DIALING.lock().unwrap().remove(&addr);
        match result {
            Ok(Some((name, id, conns))) => report(session(name, settings::my_name(), id, conns)),
            Ok(None) => {}
            // Being switched off is normal and would fill the log.
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused) => {}
            Err(e) => log!("{addr}: {e}"),
        }
    });
}

fn open_session(addr: SocketAddr) -> io::Result<Option<(String, u64, [Conn; 3])>> {
    let (me, key, id) = (settings::my_name(), key(), crate::random_u64());
    let open = |role| {
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        stream.write_all(&[SESSION])?;
        net::connect(stream, &key, &me, id, role)
    };
    let (control, name) = open(Role::Control)?;
    ANSWERED.lock().unwrap().insert(addr, name.clone());
    if !valid_name(&name) {
        return Err(bad("the other PC has an unusable name"));
    }
    if name == me {
        return Err(bad(format!("that PC is also called {me}. Give one of them another name in the settings.")));
    }
    if connected(&name) {
        return Ok(None);
    }
    Ok(Some((name, id, [control, open(Role::ConnectorRequests)?.0, open(Role::ListenerRequests)?.0])))
}

// ---- sessions ----

/// Both PCs may dial each other at once. Both then keep the session opened by the PC whose name
/// sorts first, so they never drop each other's choice.
fn register(name: &str, peer: Peer) -> bool {
    let mut peers = PEERS.lock().unwrap();
    if let Some(old) = peers.get(name) {
        let first = name.min(&settings::my_name()).to_string();
        if old.dialed_by == peer.dialed_by || peer.dialed_by != first {
            return false;
        }
        for stream in &old.streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
    peers.insert(name.into(), peer);
    true
}

/// Runs a session until the connection drops. `conns` are control, our requests, their requests.
fn session(name: String, dialed_by: String, id: u64, conns: [Conn; 3]) -> io::Result<()> {
    let [mut control, requests, serving] = conns;
    let streams = [control.tx.stream()?, requests.tx.stream()?, serving.tx.stream()?];
    let closing = [streams[0].try_clone()?, streams[1].try_clone()?, streams[2].try_clone()?];
    let client = Arc::new(Mutex::new(Client::new(requests, control.tx.stream()?)));
    let (tx, rx) = channel();
    if !register(&name, Peer { tx, client, streams, dialed_by, session: id }) {
        return Ok(());
    }
    log!("connected to {name}");
    // It may already be controlled through its login screen.
    input::resync(&name);
    thread::spawn(move || net::serve(serving, files::handler()));
    let writer = thread::spawn(move || write_loop(control.tx, rx));
    for (edge, neighbor) in crate::core::EDGES.into_iter().zip(settings::get().edges()) {
        if *neighbor == name {
            send(&name, Msg::Neighbor { edge: edge.opposite(), hint: true });
        }
    }
    let reason = loop {
        match control.rx.recv::<Msg>() {
            Ok(msg) => received(&name, msg),
            Err(e) => break e,
        }
    };
    for stream in &closing {
        let _ = stream.shutdown(Shutdown::Both);
    }
    let mut peers = PEERS.lock().unwrap();
    let ours = peers.get(&name).is_some_and(|p| p.session == id);
    if ours {
        peers.remove(&name);
    }
    drop(peers);
    if ours {
        if !guard::connected(&name) {
            input::peer_lost(&name);
        }
        log!("disconnected from {name}: {reason}");
    }
    let _ = writer.join();
    Ok(())
}

fn received(name: &str, msg: Msg) {
    match msg {
        Msg::Ping => {}
        Msg::Clipboard(payload) => clipboard::set(payload),
        Msg::Power(power) => together::follow(name, power),
        Msg::Neighbor { edge, hint } => change_settings(|s| {
            let index = crate::core::EDGES.iter().position(|e| *e == edge).unwrap();
            if hint && (!s.edges()[index].is_empty() || s.edges().iter().any(|n| *n == name)) {
                return;
            }
            remove_neighbor(s, name);
            *s.edges_mut()[index] = name.into();
        }),
        Msg::NotNeighbor => change_settings(|s| remove_neighbor(s, name)),
        msg => input::on_peer(name, msg),
    }
}

fn remove_neighbor(s: &mut Settings, name: &str) {
    for edge in s.edges_mut() {
        if edge == name {
            edge.clear();
        }
    }
}

fn change_settings(change: impl FnOnce(&mut Settings)) {
    if let Err(e) = settings::update(change, crate::settings_changed) {
        log!("could not save the settings: {e}");
    }
}

/// Tells the other PCs about layout changes, so it only has to be set up on one of them.
pub fn layout_changed(old: &Settings, new: &Settings) {
    for before in old.edges() {
        if !before.is_empty() && !new.edges().contains(&before) {
            send(before, Msg::NotNeighbor);
        }
    }
    for ((edge, before), after) in crate::core::EDGES.into_iter().zip(old.edges()).zip(new.edges()) {
        if before != after && !after.is_empty() {
            send(after, Msg::Neighbor { edge: edge.opposite(), hint: false });
        }
    }
}

pub fn name_changed() {
    disconnect_all();
}

/// Adds `next` to `msg` if one message can say both. Otherwise returns it.
fn merge(msg: &mut Msg, next: Msg) -> Option<Msg> {
    match (msg, next) {
        (Msg::Move { dx, dy }, Msg::Move { dx: x, dy: y }) => (*dx, *dy) = (dx.saturating_add(x), dy.saturating_add(y)),
        (Msg::Wheel { delta, horizontal }, Msg::Wheel { delta: more, horizontal: same }) if *horizontal == same => {
            *delta = delta.saturating_add(more)
        }
        (_, next) => return Some(next),
    }
    None
}

fn write_loop(mut tx: net::Sender, rx: Receiver<Msg>) {
    let mut pending = None;
    loop {
        let mut msg = match pending.take().map_or_else(|| rx.recv_timeout(Duration::from_secs(1)), Ok) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => Msg::Ping,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Merge what piled up while the network was busy, so the other PC never lags behind.
        while let Ok(next) = rx.try_recv() {
            pending = merge(&mut msg, next);
            if pending.is_some() {
                break;
            }
        }
        if tx.send(&msg).is_err() {
            if let Ok(stream) = tx.stream() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return;
        }
    }
}

// ---- discovery ----

fn beacon(kind: &[u8]) -> Vec<u8> {
    let port = settings::get().port.0 as u16;
    [kind, &group_tag(&key()), &port.to_le_bytes(), settings::my_name().as_bytes()].concat()
}

/// Returns port and name if the beacon belongs to our group.
fn read_beacon(data: &[u8], kind: &[u8], key: &Key) -> Option<(u16, String)> {
    let rest = data.strip_prefix(kind)?.strip_prefix(&group_tag(key))?;
    let (port, name) = rest.split_first_chunk::<2>()?;
    Some((u16::from_le_bytes(*port), String::from_utf8(name.to_vec()).ok()?))
}

/// Broadcasts on every network adapter; Windows alone would pick just one.
fn shout(data: &[u8], port: u16) {
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let addresses = (host.as_str(), 0).to_socket_addrs().into_iter().flatten().map(|a| a.ip());
    for ip in addresses.filter(IpAddr::is_ipv4) {
        if let Ok(socket) = UdpSocket::bind((ip, 0)) {
            let _ = socket.set_broadcast(true);
            let _ = socket.send_to(data, (Ipv4Addr::BROADCAST, port));
        }
    }
}

fn listen_for_beacons(socket: UdpSocket) {
    let mut buffer = [0u8; 512];
    loop {
        let Ok((size, from)) = socket.recv_from(&mut buffer) else {
            // Windows reports unreachable earlier targets here.
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let data = &buffer[..size];
        if data == INVITE_QUERY {
            if INVITE.lock().unwrap().as_ref().is_some_and(|i| i.expires > Instant::now()) {
                let port = settings::get().port.0 as u16;
                let _ = socket.send_to(&[INVITE_REPLY, &port.to_le_bytes()].concat(), from);
            }
            continue;
        }
        if !settings::get().discovery {
            continue;
        }
        let me = settings::my_name();
        let shouted = read_beacon(data, BEACON, &key());
        let Some((port, name)) = shouted.clone().or_else(|| read_beacon(data, BEACON_REPLY, &key())) else { continue };
        if name == me || connected(&name) {
            continue;
        }
        // One side dials: the one whose name sorts first. The other makes sure it is heard.
        if me < name {
            dial(SocketAddr::new(from.ip(), port));
        } else if shouted.is_some() {
            let _ = socket.send_to(&beacon(BEACON_REPLY), (from.ip(), port));
        }
    }
}

// ---- pairing ----

/// Starts accepting one new PC and returns the code to type there.
pub fn invite() -> String {
    // Taking 64 random bits modulo a million has no noticeable bias.
    let code = format!("{:06}", crate::random_u64() % 1_000_000);
    *INVITE.lock().unwrap() = Some(Invite { code: code.clone(), tries: INVITE_TRIES, expires: Instant::now() + INVITE_LIFETIME });
    code
}

pub fn end_invite() {
    *INVITE.lock().unwrap() = None;
}

/// Whether the code still works. `None` once it was used, or when there is none.
pub fn invite_open() -> Option<bool> {
    INVITE.lock().unwrap().as_ref().map(|i| i.tries > 0 && i.expires > Instant::now())
}

/// Turns the short code into a strong key. SPAKE2 gives an eavesdropper nothing to test guesses
/// against, and an active attacker a single guess per attempt.
pub fn agree(stream: &mut TcpStream, code: &str, joining: bool) -> io::Result<Key> {
    let (joiner, inviter) = (Identity::new(b"glide joiner"), Identity::new(b"glide inviter"));
    let password = Password::new(code.as_bytes());
    let (state, ours) = if joining {
        Spake2::<Ed25519Group>::start_a(&password, &joiner, &inviter)
    } else {
        Spake2::<Ed25519Group>::start_b(&password, &joiner, &inviter)
    };
    stream.write_all(&ours)?;
    let mut theirs = vec![0u8; ours.len()];
    stream.read_exact(&mut theirs)?;
    let shared = state.finish(&theirs).map_err(|e| bad(format!("{e:?}")))?;
    shared.try_into().map_err(|_| bad("unexpected key size"))
}

fn welcome_new_pc(mut stream: TcpStream) -> io::Result<()> {
    let code = {
        let mut invite = INVITE.lock().unwrap();
        let invite = invite.as_mut().filter(|i| i.tries > 0 && i.expires > Instant::now());
        let invite = invite.ok_or_else(|| bad("pairing is not open"))?;
        // Counted before the attempt, so parallel connections get no extra guesses.
        invite.tries -= 1;
        invite.code.clone()
    };
    let shared = agree(&mut stream, &code, false)?;
    let mut conn = net::handshake(stream, &shared, false).map_err(|_| bad("wrong pairing code"))?;
    let name: String = conn.rx.recv()?;
    if name == settings::my_name() {
        conn.tx.send(&Err::<(Key, String), _>("Both PCs have the same name. Change one in the settings first."))?;
        return Ok(());
    }
    conn.tx.send(&Ok::<_, String>((key(), settings::my_name())))?;
    end_invite();
    log!("paired with {name}");
    Ok(())
}

pub const NOT_FOUND: &str =
    "The other PC was not found. Does it show a code right now? If so, type its network address here, such as 192.168.1.20.";

/// Looks for a PC on the network that is showing a pairing code.
fn find_inviter() -> io::Result<SocketAddr> {
    let port = settings::get().port.0 as u16;
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let own: Vec<IpAddr> = (host.as_str(), 0).to_socket_addrs().into_iter().flatten().map(|a| a.ip()).filter(IpAddr::is_ipv4).collect();
    let sockets: Vec<UdpSocket> = own.iter().filter_map(|ip| UdpSocket::bind((*ip, 0)).ok()).collect();
    for socket in &sockets {
        socket.set_broadcast(true)?;
        socket.set_nonblocking(true)?;
    }
    for round in 0..30 {
        for socket in &sockets {
            if round % 10 == 0 {
                let _ = socket.send_to(INVITE_QUERY, (Ipv4Addr::BROADCAST, port));
            }
            let mut buffer = [0u8; 64];
            while let Ok((size, from)) = socket.recv_from(&mut buffer) {
                if let Some(Ok(port)) = buffer[..size].strip_prefix(INVITE_REPLY).map(<[u8; 2]>::try_from) {
                    if !own.contains(&from.ip()) {
                        return Ok(SocketAddr::new(from.ip(), u16::from_le_bytes(port)));
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(bad(NOT_FOUND))
}

/// Joins the group of the PC that shows `code`. Returns that PC's name.
pub fn join(code: &str, address: &str, place: impl FnOnce(&mut Settings, String)) -> io::Result<String> {
    let port = settings::get().port.0 as u16;
    let addr = if address.is_empty() {
        find_inviter()?
    } else {
        let target = if address.contains(':') { address.into() } else { format!("{address}:{port}") };
        target.to_socket_addrs()?.find(SocketAddr::is_ipv4).ok_or_else(|| bad("That address was not found."))?
    };
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    stream.write_all(&[PAIRING])?;
    let refused = |_| bad("The code was not accepted. Check it, or get a new one on the other PC.");
    let shared = agree(&mut stream, code, true).map_err(refused)?;
    let mut conn = net::handshake(stream, &shared, true).map_err(refused)?;
    conn.tx.send(&settings::my_name())?;
    let (key, name) = conn.rx.recv::<Result<(Key, String), String>>()?.map_err(bad)?;
    if !valid_name(&name) {
        return Err(bad("The other PC has an unusable name."));
    }
    store_key(key)?;
    disconnect_all();
    change_settings(|s| place(s, name.clone()));
    log!("paired with {name}");
    dial(addr);
    Ok(name)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Registers a file channel as if that PC were connected.
    pub fn install(name: &str, client: Client) -> Receiver<Msg> {
        let stream = client.control.try_clone().unwrap();
        let streams = [stream.try_clone().unwrap(), stream.try_clone().unwrap(), stream];
        let client = Arc::new(Mutex::new(client));
        let (tx, rx) = channel();
        PEERS.lock().unwrap().insert(name.into(), Peer { tx, client, streams, dialed_by: String::new(), session: 0 });
        rx
    }

    pub fn break_connection(name: &str) {
        let peer = PEERS.lock().unwrap().remove(name).unwrap();
        let _ = peer.client.lock().unwrap().control.shutdown(Shutdown::Both);
    }

    #[test]
    fn keys_parse_strictly() {
        assert_eq!(parse_key(&format!("{}\r\n", "0a".repeat(32))), Some([10; 32]));
        for bad in ["", "0a", &"zz".repeat(32), &"é".repeat(32), &"0a".repeat(33)] {
            assert_eq!(parse_key(bad), None);
        }
    }

    #[test]
    fn beacons_of_other_groups_are_ignored() {
        let data = [BEACON, &group_tag(&[1; 32]), &5u16.to_le_bytes(), b"OFFICE"].concat();
        assert_eq!(read_beacon(&data, BEACON, &[1; 32]), Some((5, "OFFICE".into())));
        assert_eq!(read_beacon(&data, BEACON, &[2; 32]), None);
        assert_eq!(read_beacon(&data[..15], BEACON, &[1; 32]), None);
    }

    #[test]
    fn only_equal_kinds_merge() {
        let wheel = |delta, horizontal| Msg::Wheel { delta, horizontal };
        let mut msg = wheel(5, true);
        assert_eq!(merge(&mut msg, wheel(-2, true)), None);
        assert_eq!(msg, wheel(3, true));
        assert_eq!(merge(&mut msg, wheel(1, false)), Some(wheel(1, false)));
        assert_eq!(merge(&mut msg, Msg::Move { dx: 1, dy: 1 }), Some(Msg::Move { dx: 1, dy: 1 }));
        assert_eq!(msg, wheel(3, true));
    }

    #[test]
    fn only_the_right_code_agrees() {
        let agree_with = |theirs: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let inviter = thread::spawn(move || agree(&mut listener.accept().unwrap().0, "123456", false).unwrap());
            let joiner = agree(&mut TcpStream::connect(addr).unwrap(), theirs, true).unwrap();
            joiner == inviter.join().unwrap()
        };
        assert!(agree_with("123456"));
        assert!(!agree_with("123457"));
    }
}
