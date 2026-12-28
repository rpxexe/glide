//! Encrypted transport (Noise NNpsk0 over TCP) and the wire messages.
//!
//! A session joins two PCs. It is three TCP connections, so a file copy can never delay mouse input:
//! control, plus one request/response file channel in each direction.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use snow::StatelessTransportState;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Raised whenever the messages change; both PCs must match.
pub const VERSION: u32 = 4;
/// The peer pings every second; silence this long means it is gone.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Long, because the first reply may have to walk a huge directory tree.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_PLAIN: usize = 65535 - 16;
const MAX_MESSAGE: usize = 64 << 20;

pub type Key = [u8; 32];

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// What a drag or the clipboard carries. `origin` is the PC that has the content; the PC it is
/// dropped on fetches it from there directly.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Payload {
    Files { origin: String, id: u64 },
    Text(String),
    /// A device-independent bitmap.
    Image { origin: String, id: u64, size: u64 },
}

/// Something that happened to a whole PC, which others may follow.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Power {
    Locked,
    /// The lock hotkey: obeyed by every PC, whatever its settings.
    LockAll,
    ScreensaverOn,
    ScreensaverOff,
    ShuttingDown,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Msg {
    Ping,
    /// The sender's user now controls the receiver. The cursor arrives from the direction of the
    /// PC `from`, which is not the sender when it passes through a third PC.
    Enter { from: String, frac: f32, drag: Option<Payload>, locks: Option<u8> },
    /// Controlled side to controlling side: the cursor returned to you.
    Leave { frac: f32, drag: Option<Payload> },
    /// Controlled side to controlling side: the cursor moved on to a third PC.
    ///
    /// The other way round, the cursor was pushed out of a protected screen of the receiver, through
    /// the edge named in `to`. Only the receiver knows which PC is there. Versions before 0.3.5
    /// ignore that, where a new kind of message would end the connection.
    Hop { to: String, frac: f32, drag: Option<Payload> },
    /// The controlling side stops controlling the receiver.
    Release,
    /// The cursor is now on this PC.
    Active(String),
    Move { dx: i32, dy: i32 },
    Button { button: u8, down: bool },
    Wheel { delta: i32, horizontal: bool },
    Key { vk: u8, scan: u16, extended: bool, down: bool },
    Clipboard(Payload),
    /// Control continues normally after a protected screen, see `guard`.
    Resync,
    /// Ctrl+Alt+Del. Only `guard` can deliver it.
    SecureAttention,
    /// The sender placed the receiver on one of its sides, so the sender is at `edge` of the
    /// receiver. A `hint` only fills gaps; otherwise the user just changed it.
    Neighbor { edge: Edge, hint: bool },
    /// The sender's user removed the receiver from the layout.
    NotNeighbor,
    Power(Power),
}

#[derive(Serialize, Deserialize, Debug)]
pub enum Request {
    List { drag: u64 },
    Image { id: u64, offset: u64 },
    Read { drag: u64, index: u32, offset: u64, len: u32 },
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub enum Role {
    Control,
    /// The connecting side sends file requests.
    ConnectorRequests,
    /// The listening side sends file requests.
    ListenerRequests,
}

#[derive(Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub name: String,
    pub session: u64,
    pub role: Role,
}

#[derive(Serialize, Deserialize)]
struct Welcome {
    version: u32,
    name: String,
}

pub fn bad<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub struct Sender {
    stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
}

pub struct Receiver {
    stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
}

impl Sender {
    pub fn send_raw(&mut self, data: &[u8]) -> io::Result<()> {
        let mut plain = Vec::with_capacity(data.len() + 4);
        plain.extend((data.len() as u32).to_le_bytes());
        plain.extend(data);
        let mut wire = Vec::with_capacity(plain.len() + plain.len() / 1000 + 64);
        let mut buf = vec![0u8; 65535];
        for chunk in plain.chunks(MAX_PLAIN) {
            let n = self.noise.write_message(self.nonce, chunk, &mut buf).map_err(bad)?;
            self.nonce += 1;
            wire.extend((n as u16).to_le_bytes());
            wire.extend(&buf[..n]);
        }
        self.stream.write_all(&wire)
    }

    pub fn send<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        self.send_raw(&postcard::to_stdvec(value).map_err(bad)?)
    }

    pub fn stream(&self) -> io::Result<TcpStream> {
        self.stream.try_clone()
    }
}

impl Receiver {
    fn frame(&mut self) -> io::Result<Vec<u8>> {
        let mut len = [0u8; 2];
        self.stream.read_exact(&mut len)?;
        let mut wire = vec![0u8; u16::from_le_bytes(len) as usize];
        self.stream.read_exact(&mut wire)?;
        let mut plain = vec![0u8; wire.len()];
        let n = self.noise.read_message(self.nonce, &wire, &mut plain).map_err(bad)?;
        self.nonce += 1;
        plain.truncate(n);
        Ok(plain)
    }

    pub fn recv_raw(&mut self) -> io::Result<Vec<u8>> {
        let mut data = self.frame()?;
        if data.len() < 4 {
            return Err(bad("short frame"));
        }
        let body = data.split_off(4);
        let total = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        if total > MAX_MESSAGE {
            return Err(bad("message too large"));
        }
        let mut data = body;
        while data.len() < total {
            let more = self.frame()?;
            if more.is_empty() {
                return Err(bad("empty continuation frame"));
            }
            data.extend(more);
        }
        if data.len() != total {
            return Err(bad("frame length mismatch"));
        }
        Ok(data)
    }

    pub fn recv<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        postcard::from_bytes(&self.recv_raw()?).map_err(bad)
    }
}

pub struct Conn {
    pub tx: Sender,
    pub rx: Receiver,
}

pub fn handshake(mut stream: TcpStream, key: &Key, initiator: bool) -> io::Result<Conn> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(CONTROL_TIMEOUT))?;
    let builder = snow::Builder::new("Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s".parse().map_err(bad)?).psk(0, key);
    let mut hs = if initiator { builder.build_initiator() } else { builder.build_responder() }.map_err(bad)?;
    // Both NNpsk0 messages are exactly an ephemeral key plus a tag.
    let mut buf = [0u8; 48];
    let mut scratch = [0u8; 48];
    for our_turn in [initiator, !initiator] {
        if our_turn {
            hs.write_message(&[], &mut buf).map_err(bad)?;
            stream.write_all(&buf)?;
        } else {
            stream.read_exact(&mut buf)?;
            hs.read_message(&buf, &mut scratch).map_err(|_| bad("peer has a different key"))?;
        }
    }
    let noise = Arc::new(hs.into_stateless_transport_mode().map_err(bad)?);
    Ok(Conn {
        tx: Sender { stream: stream.try_clone()?, noise: noise.clone(), nonce: 0 },
        rx: Receiver { stream, noise, nonce: 0 },
    })
}

pub const OTHER_VERSION: &str = "the other PC runs a different version of Glide";

fn check_version(theirs: u32) -> io::Result<()> {
    if theirs == VERSION { Ok(()) } else { Err(bad(OTHER_VERSION)) }
}

/// Opens one connection of a session and learns the other PC's name.
pub fn connect(stream: TcpStream, key: &Key, me: &str, session: u64, role: Role) -> io::Result<(Conn, String)> {
    let mut conn = handshake(stream, key, true)?;
    conn.tx.send(&Hello { version: VERSION, name: me.into(), session, role })?;
    let welcome: Welcome = conn.rx.recv()?;
    check_version(welcome.version)?;
    conn.set_role_timeout(role, true)?;
    Ok((conn, welcome.name))
}

/// The Hello doubles as key confirmation: a replayed handshake cannot produce it,
/// so nothing is trusted until it has been read.
pub fn accept(stream: TcpStream, key: &Key, me: &str) -> io::Result<(Conn, Hello)> {
    let mut conn = handshake(stream, key, false)?;
    let hello: Hello = conn.rx.recv()?;
    conn.tx.send(&Welcome { version: VERSION, name: me.into() })?;
    check_version(hello.version)?;
    conn.set_role_timeout(hello.role, false)?;
    Ok((conn, hello))
}

impl Conn {
    fn set_role_timeout(&self, role: Role, connector: bool) -> io::Result<()> {
        let we_request = role == if connector { Role::ConnectorRequests } else { Role::ListenerRequests };
        self.rx.stream.set_read_timeout(match role {
            Role::Control => Some(CONTROL_TIMEOUT),
            _ if we_request => Some(REQUEST_TIMEOUT),
            _ => None, // Serving side idles until asked; session teardown shuts the socket.
        })
    }
}

/// Requesting end of a file channel.
pub struct Client {
    conn: Conn,
    /// Shut down on any I/O error, because a half-read reply desynchronises the channel.
    pub control: TcpStream,
}

impl Client {
    pub fn new(conn: Conn, control: TcpStream) -> Self {
        Client { conn, control }
    }

    /// The outer error means the connection is gone, the inner one that the peer refused.
    /// Sends all requests before it waits for the first reply, so they share one trip over the network.
    pub fn call(&mut self, requests: &[Request]) -> io::Result<Vec<Result<Vec<u8>, String>>> {
        let sent = requests.iter().try_for_each(|r| self.conn.tx.send(r));
        let replies = sent.and_then(|_| requests.iter().map(|_| self.reply()).collect());
        replies.inspect_err(|_| {
            let _ = self.control.shutdown(Shutdown::Both);
        })
    }

    fn reply(&mut self) -> io::Result<Result<Vec<u8>, String>> {
        let mut reply = self.conn.rx.recv_raw()?;
        match reply.first() {
            Some(0) => {
                reply.remove(0);
                Ok(Ok(reply))
            }
            Some(_) => Ok(Err(String::from_utf8_lossy(&reply[1..]).into_owned())),
            None => Err(bad("empty reply")),
        }
    }
}

/// Answers file requests until the connection closes.
pub fn serve(mut conn: Conn, mut handler: impl FnMut(Request) -> io::Result<Vec<u8>>) {
    while let Ok(request) = conn.rx.recv::<Request>() {
        let reply = match handler(request) {
            Ok(mut data) => {
                data.insert(0, 0);
                data
            }
            Err(e) => {
                crate::log!("file request failed: {e}");
                let mut data = vec![1];
                data.extend(e.to_string().into_bytes());
                data
            }
        };
        if conn.tx.send_raw(&reply).is_err() {
            return;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::net::TcpListener;

    pub fn pair(client_key: Key, server_key: Key, role: Role) -> (io::Result<Conn>, io::Result<(Conn, Hello)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || accept(listener.accept().unwrap().0, &server_key, "B"));
        let client = connect(TcpStream::connect(addr).unwrap(), &client_key, "A", 7, role).map(|c| c.0);
        (client, server.join().unwrap())
    }

    #[test]
    fn messages_and_large_payloads_round_trip() {
        let (client, server) = pair([1; 32], [1; 32], Role::Control);
        let (mut client, (mut server, hello)) = (client.unwrap(), server.unwrap());
        assert_eq!((hello.session, hello.role, hello.name.as_str()), (7, Role::Control, "A"));
        let drag = Some(Payload::Files { origin: "A".into(), id: 9 });
        let msg = Msg::Enter { from: "A".into(), frac: 0.25, drag, locks: Some(1) };
        client.tx.send(&msg).unwrap();
        assert_eq!(server.rx.recv::<Msg>().unwrap(), msg);
        for size in [0, 1, MAX_PLAIN - 4, MAX_PLAIN - 3, 1 << 20] {
            let data: Vec<u8> = (0..size).map(|i| i as u8).collect();
            let expected = data.clone();
            let sender = std::thread::spawn(move || {
                server.tx.send_raw(&data).unwrap();
                server
            });
            assert_eq!(client.rx.recv_raw().unwrap(), expected);
            server = sender.join().unwrap();
        }
    }

    #[test]
    fn wrong_key_is_rejected() {
        let (client, server) = pair([1; 32], [2; 32], Role::Control);
        assert!(client.is_err());
        assert!(server.is_err());
    }
}
