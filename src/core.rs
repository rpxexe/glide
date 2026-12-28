//! Decides which PC has the cursor, without touching Windows or the network.
//!
//! Every PC runs one `Core`. It learns about hardware input through `mouse` and `key` and about
//! other PCs through `peer`, and asks the `Host` to do things. That keeps the whole hand-over
//! logic testable with several simulated PCs.

use crate::net::{Edge, Msg, Payload, Power};
use crate::settings::{Hotkey, Mods, Settings};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Point = (i32, i32);

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

pub const EDGES: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];
const CORNER: i32 = 40;

impl Edge {
    pub fn opposite(self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }

    /// How `Msg::Hop` names an edge.
    pub fn name(self) -> String {
        format!("{self:?}")
    }

    pub fn named(name: &str) -> Option<Edge> {
        EDGES.into_iter().find(|e| e.name() == name)
    }

    pub fn crossed(self, r: Area, (x, y): Point) -> bool {
        match self {
            Edge::Left => x < r.left,
            Edge::Right => x >= r.right,
            Edge::Top => y < r.top,
            Edge::Bottom => y >= r.bottom,
        }
    }

    /// Position along the edge, 0 to 1, so screens of different sizes line up.
    pub fn frac(self, r: Area, (x, y): Point) -> f32 {
        let f = match self {
            Edge::Left | Edge::Right => (y - r.top) as f32 / (r.bottom - r.top) as f32,
            Edge::Top | Edge::Bottom => (x - r.left) as f32 / (r.right - r.left) as f32,
        };
        f.clamp(0.0, 1.0)
    }

    /// Entry point just inside the edge.
    pub fn point(self, r: Area, frac: f32) -> Point {
        let frac = if frac.is_finite() { frac.clamp(0.0, 1.0) } else { 0.5 };
        let along = |from: i32, to: i32| (from + (frac * (to - from) as f32) as i32).min(to - 1);
        match self {
            Edge::Left => (r.left + 2, along(r.top, r.bottom)),
            Edge::Right => (r.right - 3, along(r.top, r.bottom)),
            Edge::Top => (along(r.left, r.right), r.top + 2),
            Edge::Bottom => (along(r.left, r.right), r.bottom - 3),
        }
    }

    /// The point just outside the edge.
    fn beyond(self, r: Area, frac: f32) -> Point {
        let (x, y) = self.point(r, frac);
        match self {
            Edge::Left => (r.left - 1, y),
            Edge::Right => (r.right, y),
            Edge::Top => (x, r.top - 1),
            Edge::Bottom => (x, r.bottom),
        }
    }

    fn near_corner(self, r: Area, (x, y): Point) -> bool {
        match self {
            Edge::Left | Edge::Right => y < r.top + CORNER || y >= r.bottom - CORNER,
            Edge::Top | Edge::Bottom => x < r.left + CORNER || x >= r.right - CORNER,
        }
    }

    pub fn strip(self, mut r: Area) -> Area {
        match self {
            Edge::Left => r.right = r.left + 8,
            Edge::Right => r.left = r.right - 8,
            Edge::Top => r.bottom = r.top + 8,
            Edge::Bottom => r.top = r.bottom - 8,
        }
        r
    }
}

/// Effects on this PC, carried out in order after `Core` returns.
#[derive(Clone, PartialEq, Debug)]
pub enum Act {
    Warp(Point),
    /// Follow another PC's movement, evenly.
    Glide(Point),
    Button(usize, bool),
    Wheel(i32, bool),
    Key { vk: u8, scan: u16, extended: bool, down: bool },
    /// Hide and centre the cursor while another PC has it.
    Park,
    /// Remove the parking or catching window.
    Hide,
    /// Show a drop target along this edge to catch a drag.
    Catch(Edge),
    /// Continue another PC's drag here.
    DragIn(Payload, Point),
    CancelDrag,
    /// Match Caps, Num and Scroll Lock to these bits.
    Locks(u8),
    /// The PC that has the cursor changed.
    ActiveChanged,
    LockThisPc,
}

pub trait Host {
    fn settings(&self) -> Arc<Settings>;
    fn name(&self) -> String;
    fn desktop(&self) -> Area;
    /// Nearest point that is on a monitor.
    fn clamp(&self, at: Point) -> Point;
    fn cursor(&self) -> Point;
    fn now(&self) -> Instant;
    fn locks(&self) -> u8;
    /// Whether this key, or any mouse button, is down as far as this PC's programs know.
    fn key_down(&self, vk: u8) -> bool;
    fn button_down(&self) -> bool;
    /// A full-screen or excluded program is in front.
    fn blocked(&self, settings: &Settings) -> bool;
    /// What a drag that came from another PC is carrying, while it runs here.
    fn dragging(&self) -> Option<Payload>;
    /// Stops an incoming drag that has not started yet. True if there was one.
    fn abort_pending_drag(&mut self) -> bool;
    fn connected(&self, peer: &str) -> bool;
    fn peers(&self) -> Vec<String>;
    fn send(&mut self, peer: &str, msg: Msg);
    fn act(&mut self, act: Act);
}

#[derive(Clone, PartialEq, Debug)]
pub enum Mode {
    /// The cursor is here, driven by this PC's mouse.
    Local,
    /// This PC's mouse and keyboard drive that PC.
    Remote(String),
    /// That PC drives this one.
    Controlled(String),
}

/// What the cursor is after while an administrator window keeps input from us.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Reach {
    Nothing,
    /// It rests against this edge, with a PC behind it.
    Edge(Edge),
    /// It is on another PC already.
    Away,
}

/// A key or button release goes wherever its press went, even if the cursor moved in between.
#[derive(Clone, Copy, PartialEq)]
enum Owner {
    Nobody,
    Here,
    Peer,
}

/// An attempt to pull a drag off this PC at the screen edge.
struct Catch {
    edge: Edge,
    started: Instant,
    payload: Option<Payload>,
    /// We injected the button release that makes the source program drop onto our strip.
    lifted: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Mouse {
    Move(Point),
    Button(usize, bool),
    Wheel(i32, bool),
}

#[derive(Clone, Copy, Debug)]
pub struct KeyEvent {
    pub vk: u8,
    pub scan: u16,
    pub extended: bool,
    pub down: bool,
}

pub struct Core {
    pub mode: Mode,
    pub paused: bool,
    /// A shortcut is being recorded, so none of them act.
    pub recording: bool,
    /// The PC that has the cursor. Empty means this one, until something says otherwise.
    pub active: String,
    /// Cursor position while controlled, as the real one lags behind injection, or where it came home.
    pos: Point,
    keys: [Owner; 256],
    buttons: [Owner; 5],
    /// What the peer currently holds down here, as (scan, extended).
    held_keys: [Option<(u16, bool)>; 256],
    held_buttons: [bool; 5],
    catch: Option<Catch>,
    next_catch: Option<Instant>,
    /// Edge being pushed against, and since when.
    pushing: Option<(Edge, Instant)>,
    /// Fractions of pixels and scroll steps left over from speed scaling.
    rest: (i64, i64, i64, i64),
    /// Scrolling that does not make a whole step yet, vertical and horizontal.
    steps: [i32; 2],
    last_peer: String,
    /// Where the cursor was before we last moved it far, and when.
    moved_from: Option<(Point, Instant)>,
}

/// One step of a mouse wheel.
const NOTCH: i32 = 120;
const VK_ESCAPE: u8 = 0x1B;

fn scale(value: i32, percent: u32, rest: &mut i64) -> i32 {
    let total = value as i64 * percent as i64 + *rest;
    *rest = total % 100;
    (total / 100) as i32
}

impl Core {
    pub const fn new() -> Core {
        Core {
            mode: Mode::Local,
            paused: false,
            recording: false,
            active: String::new(),
            pos: (0, 0),
            keys: [Owner::Nobody; 256],
            buttons: [Owner::Nobody; 5],
            held_keys: [None; 256],
            held_buttons: [false; 5],
            catch: None,
            next_catch: None,
            pushing: None,
            rest: (0, 0, 0, 0),
            steps: [0; 2],
            last_peer: String::new(),
            moved_from: None,
        }
    }

    // ---- helpers ----

    fn edge_of(&self, h: &dyn Host, peer: &str) -> Option<Edge> {
        EDGES.into_iter().zip(h.settings().edges()).find(|(_, name)| *name == peer).map(|(edge, _)| edge)
    }

    fn neighbor(&self, h: &dyn Host, edge: Edge) -> Option<String> {
        let settings = h.settings();
        let name = EDGES.into_iter().zip(settings.edges()).find(|(e, _)| *e == edge).unwrap().1.clone();
        (!name.is_empty()).then_some(name)
    }

    fn holds(&self, mods: Mods) -> bool {
        let key = |vk: usize| self.keys[vk] != Owner::Nobody || self.held_keys[vk].is_some();
        (!mods.ctrl || key(0xA2) || key(0xA3) || key(0x11))
            && (!mods.alt || key(0xA4) || key(0xA5) || key(0x12))
            && (!mods.shift || key(0xA0) || key(0xA1) || key(0x10))
            && (!mods.win || key(0x5B) || key(0x5C))
    }

    fn pressed(&self, hotkey: Option<Hotkey>, vk: u8) -> bool {
        hotkey.is_some_and(|k| k.vk == vk && self.holds(k.mods))
    }

    /// Where a cursor coming from `peer` appears.
    fn entry(&self, h: &dyn Host, peer: &str, frac: f32) -> Point {
        let r = h.desktop();
        h.clamp(match self.edge_of(h, peer) {
            Some(edge) => edge.point(r, frac),
            None => ((r.left + r.right) / 2, (r.top + r.bottom) / 2),
        })
    }

    fn set_active(&mut self, h: &mut dyn Host, name: &str) {
        if self.active == name {
            return;
        }
        self.active = name.into();
        for peer in h.peers() {
            h.send(&peer, Msg::Active(name.into()));
        }
        h.act(Act::ActiveChanged);
    }

    /// The edge the cursor is leaving through and the PC behind it, if the user's settings allow it.
    fn exit(&mut self, h: &dyn Host, at: Point) -> Option<(Edge, String)> {
        let r = h.desktop();
        let found = EDGES.into_iter().filter(|e| e.crossed(r, at)).find_map(|e| self.neighbor(h, e).map(|n| (e, n)));
        let Some((edge, peer)) = found else {
            self.pushing = None;
            return None;
        };
        let s = h.settings();
        let since = match self.pushing {
            Some((e, since)) if e == edge => since,
            _ => h.now(),
        };
        self.pushing = Some((edge, since));
        let allowed = s.edge_switching
            && !self.paused
            && self.holds(s.edge_modifier)
            && !(s.skip_corners && edge.near_corner(r, at))
            && h.now().duration_since(since) >= Duration::from_millis(s.edge_delay.0 as u64)
            && !h.blocked(&s);
        allowed.then_some((edge, peer))
    }

    /// Forgets keys and buttons that went up unseen. Otherwise their next press would stay here too.
    fn forget_released(&mut self, h: &dyn Host) {
        for vk in 0..=255u8 {
            if self.keys[vk as usize] == Owner::Here && !h.key_down(vk) {
                self.keys[vk as usize] = Owner::Nobody;
            }
        }
        if !h.button_down() {
            self.buttons.iter_mut().filter(|b| **b == Owner::Here).for_each(|b| *b = Owner::Nobody);
        }
    }

    /// Input is visible again after an administrator window or prompt hid it.
    pub fn regained(&mut self, h: &mut dyn Host) {
        self.forget_released(h);
        // Whether these are still held is unknown, because this PC never saw them go down.
        let remote = match &self.mode {
            Mode::Remote(peer) => Some(peer.clone()),
            _ => None,
        };
        for vk in 0..=255u8 {
            if self.keys[vk as usize] == Owner::Peer {
                self.keys[vk as usize] = Owner::Nobody;
                if let Some(peer) = &remote {
                    h.send(peer, Msg::Key { vk, scan: 0, extended: false, down: false });
                }
            }
        }
        for button in 0..5 {
            if self.buttons[button] == Owner::Peer {
                self.buttons[button] = Owner::Nobody;
                if let Some(peer) = &remote {
                    h.send(peer, Msg::Button { button: button as u8, down: false });
                }
            }
        }
    }

    pub fn reach(&self, h: &dyn Host) -> Reach {
        match self.mode {
            Mode::Remote(_) => return Reach::Away,
            Mode::Controlled(_) => return Reach::Nothing,
            Mode::Local => {}
        }
        let (s, r, at) = (h.settings(), h.desktop(), h.cursor());
        let touches = |e: &Edge| {
            let (dx, dy) = match e {
                Edge::Left => (-1, 0),
                Edge::Right => (1, 0),
                Edge::Top => (0, -1),
                Edge::Bottom => (0, 1),
            };
            e.crossed(r, (at.0 + dx, at.1 + dy)) && !(s.skip_corners && e.near_corner(r, at))
        };
        let leads = |e: &Edge| self.neighbor(h, *e).is_some_and(|n| h.connected(&n));
        match EDGES.into_iter().find(|e| touches(e) && leads(e)) {
            Some(edge) if s.edge_switching && !self.paused && !h.blocked(&s) => Reach::Edge(edge),
            _ => Reach::Nothing,
        }
    }

    fn go_remote(&mut self, h: &mut dyn Host, peer: &str, from: &str, frac: f32, drag: Option<Payload>) {
        self.forget_released(h);
        let locks = h.settings().sync_lock_keys.then(|| h.locks());
        self.moved_from = Some((h.cursor(), h.now()));
        self.mode = Mode::Remote(peer.into());
        self.last_peer = peer.into();
        self.pushing = None;
        self.rest = (0, 0, 0, 0);
        self.steps = [0; 2];
        h.send(peer, Msg::Enter { from: from.into(), frac, drag, locks });
        h.act(Act::Park);
        self.set_active(h, peer);
    }

    fn come_home(&mut self, h: &mut dyn Host, at: Option<Point>) {
        self.mode = Mode::Local;
        // First, because hiding may return the focus to an administrator window, and then Windows
        // no longer lets us move the cursor.
        self.moved_from = None;
        if let Some(at) = at {
            self.moved_from = Some((h.cursor(), h.now()));
            self.pos = at;
            h.act(Act::Warp(at));
        }
        h.act(Act::Hide);
        let me = h.name();
        self.set_active(h, &me);
    }

    /// The controlling PC's cursor left this one: let go of everything it was holding.
    fn depart(&mut self, h: &mut dyn Host) {
        self.mode = Mode::Local;
        self.catch = None;
        self.pushing = None;
        // Before the button release, which would otherwise complete the drop.
        if h.abort_pending_drag() {
            self.held_buttons[0] = false;
        } else if h.dragging().is_some() {
            h.act(Act::CancelDrag);
        }
        for (button, held) in std::mem::take(&mut self.held_buttons).into_iter().enumerate() {
            if held {
                h.act(Act::Button(button, false));
            }
        }
        for vk in 0..256 {
            if let Some((scan, extended)) = self.held_keys[vk].take() {
                h.act(Act::Key { vk: vk as u8, scan, extended, down: false });
            }
        }
    }

    /// Passes the cursor from this controlled PC on to `to`, by telling the controlling PC.
    fn hand_over(&mut self, h: &mut dyn Host, controller: &str, to: String, frac: f32, drag: Option<Payload>) {
        self.depart(h);
        let msg = if to == controller { Msg::Leave { frac, drag } } else { Msg::Hop { to, frac, drag } };
        h.send(controller, msg);
    }

    fn begin_catch(&mut self, h: &mut dyn Host, edge: Edge) {
        let waiting = self.next_catch.is_some_and(|t| h.now() < t);
        if self.catch.is_none() && !waiting && h.settings().drag_drop {
            self.catch = Some(Catch { edge, started: h.now(), payload: None, lifted: false });
            h.act(Act::Catch(edge));
        }
    }

    // ---- hardware input; returning true keeps it from this PC's programs ----

    pub fn mouse(&mut self, h: &mut dyn Host, event: Mouse) -> bool {
        match event {
            Mouse::Move(at) => self.mouse_moved(h, at),
            Mouse::Wheel(delta, horizontal) => {
                let Mode::Remote(peer) = self.mode.clone() else { return false };
                let s = h.settings();
                // Each direction keeps its own remainder.
                let rest = if horizontal { &mut self.rest.3 } else { &mut self.rest.2 };
                let mut delta = scale(delta, s.scroll_speed.0, rest);
                if !s.smooth_scroll {
                    let steps = &mut self.steps[horizontal as usize];
                    *steps += delta;
                    delta = *steps / NOTCH * NOTCH;
                    *steps -= delta;
                }
                if delta != 0 {
                    h.send(&peer, Msg::Wheel { delta: if s.reverse_scroll { -delta } else { delta }, horizontal });
                }
                true
            }
            Mouse::Button(button, down) => {
                let remote = match &self.mode {
                    Mode::Remote(peer) => Some(peer.clone()),
                    _ => None,
                };
                let owner = match (down, &remote) {
                    (true, Some(_)) => Owner::Peer,
                    (true, None) => Owner::Here,
                    (false, _) => self.buttons[button],
                };
                self.buttons[button] = if down { owner } else { Owner::Nobody };
                if owner == Owner::Peer {
                    if let Some(peer) = remote {
                        h.send(&peer, Msg::Button { button: button as u8, down });
                    }
                    return true;
                }
                if button == 0 && !down && self.mode == Mode::Local {
                    if self.catch.take().is_some() {
                        h.act(Act::Hide);
                    }
                    return h.abort_pending_drag();
                }
                false
            }
        }
    }

    /// Whether `at` was worked out before we moved the cursor to `to`. Windows would put the cursor
    /// back there, so such a movement has to be dropped.
    fn outdated(&mut self, h: &dyn Host, at: Point, to: Point) -> bool {
        let Some((from, when)) = self.moved_from else { return false };
        let distance = |a: Point, b: Point| (a.0 as i64 - b.0 as i64).pow(2) + (a.1 as i64 - b.1 as i64).pow(2);
        let outdated = h.now().duration_since(when) < Duration::from_millis(300) && distance(at, from) < distance(at, to);
        if !outdated {
            // Movements arrive in order, so the later ones are right as well.
            self.moved_from = None;
        }
        outdated
    }

    fn mouse_moved(&mut self, h: &mut dyn Host, at: Point) -> bool {
        match self.mode.clone() {
            Mode::Remote(peer) => {
                let (x, y) = h.cursor();
                if self.outdated(h, at, (x, y)) {
                    return true;
                }
                let speed = h.settings().cursor_speed.0;
                let dx = scale(at.0 - x, speed, &mut self.rest.0);
                let dy = scale(at.1 - y, speed, &mut self.rest.1);
                if (dx, dy) != (0, 0) {
                    h.send(&peer, Msg::Move { dx, dy });
                }
                true
            }
            Mode::Controlled(_) => {
                self.pos = h.clamp(at);
                false
            }
            Mode::Local => {
                if self.outdated(h, at, self.pos) {
                    return true;
                }
                if h.peers().is_empty() {
                    return false;
                }
                let me = h.name();
                self.set_active(h, &me);
                let Some((edge, peer)) = self.exit(h, at) else { return false };
                if !h.connected(&peer) {
                    return false;
                }
                let frac = edge.frac(h.desktop(), at);
                if self.buttons.iter().all(|b| *b == Owner::Nobody) {
                    self.go_remote(h, &peer, &me, frac, None);
                    return true;
                }
                if self.buttons[0] == Owner::Here {
                    match h.dragging() {
                        // A drag that came from another PC moves on, or goes back.
                        Some(payload) => {
                            h.act(Act::CancelDrag);
                            h.act(Act::Button(0, false));
                            self.buttons[0] = Owner::Peer;
                            self.go_remote(h, &peer, &me, frac, Some(payload));
                            return true;
                        }
                        None => self.begin_catch(h, edge),
                    }
                }
                false
            }
        }
    }

    pub fn key(&mut self, h: &mut dyn Host, e: KeyEvent) -> bool {
        let slot = e.vk as usize;
        let first = self.keys[slot] == Owner::Nobody;
        let remote = match &self.mode {
            Mode::Remote(peer) => Some(peer.clone()),
            _ => None,
        };
        let owner = match (first, &remote) {
            (false, _) => self.keys[slot],
            (true, Some(_)) if e.down => Owner::Peer,
            (true, _) => Owner::Here,
        };
        if e.down && first && self.hotkey(h, e.vk, None) {
            // Its repeats and release are swallowed too.
            self.keys[slot] = Owner::Peer;
            return true;
        }
        self.keys[slot] = if e.down { owner } else { Owner::Nobody };
        // The drag loop has no keyboard focus, so it would not notice Escape.
        if e.down && e.vk == VK_ESCAPE && self.mode == Mode::Local && h.dragging().is_some() {
            h.act(Act::CancelDrag);
            return true;
        }
        if owner == Owner::Peer {
            if let Some(peer) = remote {
                h.send(&peer, Msg::Key { vk: e.vk, scan: e.scan, extended: e.extended, down: e.down });
            }
        }
        owner == Owner::Peer
    }

    /// A shortcut that Windows reported itself, while an administrator window hid the keys from us.
    pub fn shortcut(&mut self, h: &mut dyn Host, key: Hotkey) {
        self.hotkey(h, key.vk, Some(key));
    }

    fn hotkey(&mut self, h: &mut dyn Host, vk: u8, reported: Option<Hotkey>) -> bool {
        let s = h.settings();
        let pressed = |core: &Core, key| if reported.is_some() { key == reported } else { core.pressed(key, vk) };
        if self.recording {
            return false;
        }
        if pressed(self, s.pause_key) {
            self.paused = !self.paused;
            return true;
        }
        if pressed(self, s.lock_key) {
            for peer in h.peers() {
                h.send(&peer, Msg::Power(Power::LockAll));
            }
            h.act(Act::LockThisPc);
            return true;
        }
        if let (true, Mode::Remote(peer)) = (pressed(self, s.secure_key), &self.mode) {
            h.send(&peer.clone(), Msg::SecureAttention);
            return true;
        }
        if pressed(self, s.switch_key) {
            let me = h.name();
            let target = match self.mode {
                Mode::Remote(_) => me,
                _ => {
                    let mut candidates = vec![self.last_peer.clone()];
                    candidates.extend(s.edges().into_iter().cloned());
                    candidates.extend(h.peers());
                    candidates.into_iter().find(|c| h.connected(c)).unwrap_or(me)
                }
            };
            self.jump(h, &target);
            return true;
        }
        if let Some((name, _)) = s.jump_keys.iter().find(|(_, key)| pressed(self, Some(*key))) {
            self.jump(h, name);
            return true;
        }
        false
    }

    /// Moves the cursor to a PC directly. Does nothing if that PC is not reachable.
    pub fn jump(&mut self, h: &mut dyn Host, target: &str) {
        let me = h.name();
        if matches!(&self.mode, Mode::Controlled(_)) || self.mode == Mode::Remote(target.into()) {
            return;
        }
        if target != me && !h.connected(target) {
            return;
        }
        if let Mode::Remote(old) = self.mode.clone() {
            h.send(&old, Msg::Release);
            self.come_home(h, None);
        }
        if target != me && self.buttons.iter().all(|b| *b != Owner::Here) {
            self.go_remote(h, target, &me, 0.5, None);
        }
    }

    // ---- other PCs ----

    pub fn peer(&mut self, h: &mut dyn Host, sender: &str, msg: Msg) {
        match msg {
            Msg::Enter { from, frac, drag, locks } => {
                match self.mode.clone() {
                    // Both users crossed at the same moment: one side has to win.
                    Mode::Remote(peer) if peer == sender && h.name().as_str() < sender => return,
                    Mode::Remote(peer) if peer != sender => h.send(&peer, Msg::Release),
                    Mode::Controlled(other) if other != sender => {
                        self.depart(h);
                        h.send(&other, Msg::Leave { frac: 0.5, drag: None });
                    }
                    _ => {}
                }
                let at = self.entry(h, &from, frac);
                self.mode = Mode::Controlled(sender.into());
                self.pos = at;
                self.held_buttons[0] = drag.is_some();
                h.act(Act::Hide);
                if let Some(locks) = locks.filter(|_| h.settings().sync_lock_keys) {
                    h.act(Act::Locks(locks));
                }
                h.act(match drag {
                    Some(payload) => Act::DragIn(payload, at),
                    None => Act::Warp(at),
                });
            }
            Msg::Leave { frac, drag } => {
                if self.mode == Mode::Remote(sender.into()) {
                    let at = self.entry(h, sender, frac);
                    // The user still physically holds the button; its release now belongs to this PC.
                    let drag = drag.filter(|_| self.buttons[0] == Owner::Peer);
                    self.come_home(h, drag.is_none().then_some(at));
                    if let Some(payload) = drag {
                        self.buttons[0] = Owner::Here;
                        h.act(Act::DragIn(payload, at));
                    }
                }
            }
            Msg::Hop { to, frac, drag } => {
                if self.mode == Mode::Controlled(sender.into()) {
                    let beyond = Edge::named(&to).map(|e| e.beyond(h.desktop(), frac));
                    if let Some((_, next)) = beyond.and_then(|at| self.exit(h, at)) {
                        self.hand_over(h, sender, next, frac, None);
                    }
                } else if self.mode == Mode::Remote(sender.into()) {
                    // Whatever a protected screen there still holds down.
                    h.send(sender, Msg::Release);
                    let drag = drag.filter(|_| self.buttons[0] == Owner::Peer);
                    if to == h.name() || h.connected(&to) {
                        self.go_remote(h, &to, sender, frac, drag);
                    } else {
                        // Unreachable: back in where it came out.
                        self.go_remote(h, sender, &to, frac, drag);
                    }
                }
            }
            Msg::Release => {
                if self.mode == Mode::Controlled(sender.into()) {
                    self.depart(h);
                    h.act(Act::Hide);
                }
            }
            Msg::Resync => {
                let controlled = self.mode == Mode::Controlled(sender.into());
                if !controlled && self.mode != Mode::Local {
                    return;
                }
                self.mode = Mode::Controlled(sender.into());
                self.pos = h.cursor();
                // Releases sent while the protected screen showed never arrived.
                for vk in [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C] {
                    if self.held_keys[vk as usize].is_none() && self.keys[vk as usize] == Owner::Nobody {
                        let extended = matches!(vk, 0xA3 | 0xA5 | 0x5B | 0x5C);
                        h.act(Act::Key { vk, scan: 0, extended, down: false });
                    }
                }
            }
            Msg::Active(name) => {
                if self.active != name {
                    self.active = name;
                    h.act(Act::ActiveChanged);
                }
            }
            Msg::Move { dx, dy } => {
                if self.mode == Mode::Controlled(sender.into()) {
                    self.controlled_move(h, sender, dx, dy);
                }
            }
            Msg::Button { button, down } => {
                let button = button as usize;
                let controlled = self.mode == Mode::Controlled(sender.into());
                if !controlled || button >= 5 || (!down && !self.held_buttons[button]) {
                    return;
                }
                self.held_buttons[button] = down;
                if button == 0 && !down {
                    if self.catch.take().is_some() {
                        h.act(Act::Hide);
                    }
                    if h.abort_pending_drag() {
                        return;
                    }
                }
                h.act(Act::Button(button, down));
            }
            Msg::Wheel { delta, horizontal } => {
                if self.mode == Mode::Controlled(sender.into()) {
                    h.act(Act::Wheel(delta, horizontal));
                }
            }
            Msg::Key { vk, scan, extended, down } => {
                let controlled = self.mode == Mode::Controlled(sender.into());
                if !controlled || (!down && self.held_keys[vk as usize].is_none()) {
                    return;
                }
                if down && vk == VK_ESCAPE && h.dragging().is_some() {
                    h.act(Act::CancelDrag);
                    return;
                }
                self.held_keys[vk as usize] = down.then_some((scan, extended));
                h.act(Act::Key { vk, scan, extended, down });
            }
            // Handled before they get here.
            Msg::Ping | Msg::SecureAttention | Msg::Clipboard(_) | Msg::Neighbor { .. } | Msg::NotNeighbor | Msg::Power(_) => {}
        }
    }

    fn controlled_move(&mut self, h: &mut dyn Host, sender: &str, dx: i32, dy: i32) {
        let to = (self.pos.0.saturating_add(dx), self.pos.1.saturating_add(dy));
        if let Some((edge, next)) = self.exit(h, to) {
            let frac = edge.frac(h.desktop(), to);
            if self.held_buttons.iter().all(|held| !held) {
                return self.hand_over(h, sender, next, frac, None);
            }
            if self.held_buttons[0] {
                match h.dragging() {
                    Some(payload) => return self.hand_over(h, sender, next, frac, Some(payload)),
                    None => self.begin_catch(h, edge),
                }
            }
        }
        self.pos = h.clamp(to);
        h.act(Act::Glide(self.pos));
    }

    /// Takes up normal control of `peer` where a protected screen, or its login, left off.
    pub fn resync(&mut self, h: &mut dyn Host, peer: &str) {
        if self.mode == Mode::Remote(peer.into()) {
            h.send(peer, Msg::Resync);
        }
    }

    /// The cursor left a protected screen of `peer` through `edge`.
    pub fn guard_out(&mut self, h: &mut dyn Host, peer: &str, edge: Edge, frac: f32) {
        if self.mode != Mode::Remote(peer.into()) {
            return;
        }
        if self.edge_of(h, peer) == Some(edge.opposite()) {
            h.send(peer, Msg::Release);
            let at = self.entry(h, peer, frac);
            self.come_home(h, Some(at));
        } else {
            h.send(peer, Msg::Hop { to: edge.name(), frac, drag: None });
        }
    }

    pub fn peer_lost(&mut self, h: &mut dyn Host, peer: &str) {
        if self.mode == Mode::Remote(peer.into()) {
            self.come_home(h, None);
        } else if self.mode == Mode::Controlled(peer.into()) {
            self.depart(h);
            h.act(Act::Hide);
        }
        if self.active == peer || h.peers().is_empty() {
            let me = h.name();
            self.set_active(h, &me);
        }
    }

    /// This PC shows its lock screen, where nothing can be controlled.
    pub fn locked(&mut self, h: &mut dyn Host) {
        match self.mode.clone() {
            Mode::Remote(peer) => {
                h.send(&peer, Msg::Release);
                self.come_home(h, None);
            }
            Mode::Controlled(peer) => {
                self.depart(h);
                h.send(&peer, Msg::Leave { frac: 0.5, drag: None });
            }
            Mode::Local => {}
        }
        // Releases that happen on the lock screen are never reported.
        self.keys = [Owner::Nobody; 256];
        self.buttons = [Owner::Nobody; 5];
    }

    /// Whether the button is still held for a drag that is about to continue here.
    pub fn drag_wanted(&self) -> bool {
        match self.mode {
            Mode::Local => self.buttons[0] == Owner::Here,
            Mode::Controlled(_) => self.held_buttons[0],
            Mode::Remote(_) => false,
        }
    }

    // ---- pulling a drag off this PC ----

    /// The strip received a drag. True if it should now be lifted with `drag_lifted`.
    pub fn drag_caught(&mut self, payload: Payload) -> bool {
        match &mut self.catch {
            Some(catch) => {
                catch.payload = Some(payload);
                true
            }
            None => false,
        }
    }

    /// Ends the local drag over the strip by releasing the button.
    pub fn drag_lifted(&mut self, h: &mut dyn Host) {
        if let Some(catch) = &mut self.catch {
            catch.lifted = true;
            h.act(Act::Button(0, false));
        }
    }

    /// The drag over the strip ended. True if it now continues on another PC.
    pub fn drag_ended(&mut self, h: &mut dyn Host) -> bool {
        h.act(Act::Hide);
        let Some(catch) = self.catch.take().filter(|c| c.lifted) else { return false };
        let Some(next) = self.neighbor(h, catch.edge) else { return false };
        let frac = catch.edge.frac(h.desktop(), h.cursor());
        match self.mode.clone() {
            Mode::Local if h.connected(&next) => {
                self.buttons[0] = Owner::Peer;
                let me = h.name();
                self.go_remote(h, &next, &me, frac, catch.payload);
            }
            Mode::Controlled(controller) => {
                self.held_buttons[0] = false;
                self.hand_over(h, &controller, next, frac, catch.payload);
            }
            _ => return false,
        }
        true
    }

    /// Called regularly while the strip is shown. False once it is no longer needed.
    pub fn catch_tick(&mut self, h: &mut dyn Host) -> bool {
        // Nothing by now: a window move, text selection or similar, not a drag we can send.
        let stale = |c: &Catch| c.payload.is_none() || h.now().duration_since(c.started) > Duration::from_secs(3);
        if self.catch.as_ref().is_some_and(stale) {
            self.catch = None;
            self.next_catch = Some(h.now() + Duration::from_millis(500));
            h.act(Act::Hide);
        }
        self.catch.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// One simulated PC: 1000 by 1000 pixels, applying its own effects like Windows would.
    struct Pc {
        name: &'static str,
        settings: Settings,
        cursor: Point,
        drag: Option<Payload>,
        blocked: bool,
        online: Vec<&'static str>,
        now: Instant,
        out: Vec<(String, Msg)>,
        acts: Vec<Act>,
        down: Vec<usize>,
        keys: Vec<u8>,
        /// Physical keys this PC saw go down.
        held: Vec<u8>,
    }

    impl Host for Pc {
        fn settings(&self) -> Arc<Settings> { Arc::new(self.settings.clone()) }
        fn name(&self) -> String { self.name.into() }
        fn desktop(&self) -> Area { Area { left: 0, top: 0, right: 1000, bottom: 1000 } }
        fn clamp(&self, (x, y): Point) -> Point { (x.clamp(0, 999), y.clamp(0, 999)) }
        fn cursor(&self) -> Point { self.cursor }
        fn now(&self) -> Instant { self.now }
        fn locks(&self) -> u8 { 0 }
        fn key_down(&self, vk: u8) -> bool { self.held.contains(&vk) }
        fn button_down(&self) -> bool { !self.down.is_empty() }
        fn blocked(&self, _: &Settings) -> bool { self.blocked }
        fn dragging(&self) -> Option<Payload> { self.drag.clone() }
        fn abort_pending_drag(&mut self) -> bool { false }
        fn connected(&self, peer: &str) -> bool { self.online.iter().any(|p| *p == peer) }
        fn peers(&self) -> Vec<String> { self.online.iter().map(|p| p.to_string()).collect() }
        fn send(&mut self, peer: &str, msg: Msg) { self.out.push((peer.into(), msg)); }
        fn act(&mut self, act: Act) {
            match &act {
                Act::Warp(p) | Act::Glide(p) => self.cursor = *p,
                Act::Park => self.cursor = (500, 500),
                Act::Button(b, true) => self.down.push(*b),
                Act::Button(b, false) => self.down.retain(|d| d != b),
                Act::Key { vk, down: true, .. } => self.keys.push(*vk),
                Act::Key { vk, down: false, .. } => self.keys.retain(|k| k != vk),
                Act::DragIn(p, at) => (self.drag, self.cursor) = (Some(p.clone()), *at),
                Act::CancelDrag => self.drag = None,
                _ => {}
            }
            self.acts.push(act);
        }
    }

    struct Net(Vec<(Core, Pc)>);

    /// Three PCs in a row: A - B - C, all connected to each other.
    fn row() -> Net {
        let make = |name, left: &str, right: &str, online: [&'static str; 2]| {
            let settings = Settings { left: left.into(), right: right.into(), ..Default::default() };
            let pc = Pc {
                name, settings, cursor: (500, 500), drag: None, blocked: false, online: online.to_vec(), now: Instant::now(),
                out: vec![], acts: vec![], down: vec![], keys: vec![], held: vec![],
            };
            (Core::new(), pc)
        };
        Net(vec![make("A", "", "B", ["B", "C"]), make("B", "A", "C", ["A", "C"]), make("C", "B", "", ["A", "B"])])
    }

    impl Net {
        /// Delivers messages until everything is quiet.
        fn settle(&mut self) {
            let mut queue = VecDeque::new();
            loop {
                for (_, pc) in &mut self.0 {
                    queue.extend(pc.out.drain(..).map(|(to, msg)| (pc.name, to, msg)));
                }
                let Some((from, to, msg)) = queue.pop_front() else { return };
                let (core, pc) = self.0.iter_mut().find(|(_, pc)| pc.name == to).unwrap();
                core.peer(pc, from, msg);
            }
        }

        /// Moves PC `i`'s physical mouse. Returns whether the event was kept from its programs.
        fn push(&mut self, i: usize, dx: i32, dy: i32) -> bool {
            let (core, pc) = &mut self.0[i];
            // These big steps stand for a longer movement, long after any jump.
            core.moved_from = None;
            let at = (pc.cursor.0 + dx, pc.cursor.1 + dy);
            let kept = core.mouse(pc, Mouse::Move(at));
            if !kept {
                pc.cursor = pc.clamp(at);
            }
            self.settle();
            kept
        }

        fn button(&mut self, i: usize, down: bool) {
            let (core, pc) = &mut self.0[i];
            if !core.mouse(pc, Mouse::Button(0, down)) {
                if down { pc.down.push(0) } else { pc.down.clear() }
                if !down { pc.drag = None }
            }
            self.settle();
        }

        fn key(&mut self, i: usize, vk: u8, down: bool) -> bool {
            let (core, pc) = &mut self.0[i];
            let kept = core.key(pc, KeyEvent { vk, scan: 1, extended: false, down });
            pc.held.retain(|k| *k != vk);
            if down && !kept {
                pc.held.push(vk);
            }
            self.settle();
            kept
        }

        fn modes(&self) -> [Mode; 3] { [0, 1, 2].map(|i| self.0[i].0.mode.clone()) }

        /// Starts a drag on PC `i` at its edge the way Windows reports it to the strip.
        fn lift(&mut self, i: usize, payload: Payload) {
            let (core, pc) = &mut self.0[i];
            assert!(matches!(pc.acts.last(), Some(Act::Catch(_))) || pc.acts.iter().any(|a| matches!(a, Act::Catch(_))));
            assert!(core.drag_caught(payload));
            core.drag_lifted(pc);
            assert!(core.drag_ended(pc));
            self.settle();
        }
    }

    fn remote(name: &str) -> Mode { Mode::Remote(name.into()) }
    fn controlled(name: &str) -> Mode { Mode::Controlled(name.into()) }
    fn files(origin: &str) -> Payload { Payload::Files { origin: origin.into(), id: 5 } }

    #[test]
    fn cursor_travels_the_row_and_back() {
        let mut net = row();
        net.push(0, 0, -250);
        assert!(net.push(0, 600, 0));
        assert_eq!(net.modes(), [remote("B"), controlled("A"), Mode::Local]);
        assert_eq!(net.0[1].1.cursor, (2, 250));
        net.push(0, 100, 50);
        assert_eq!(net.0[1].1.cursor, (102, 300));
        net.push(0, 2000, 0);
        assert_eq!(net.modes(), [remote("C"), Mode::Local, controlled("A")]);
        assert_eq!(net.0[2].1.cursor, (2, 300));
        assert!(net.0.iter().all(|(core, _)| core.active == "C"));
        net.push(0, -100, 0);
        assert_eq!(net.modes(), [remote("B"), controlled("A"), Mode::Local]);
        assert_eq!(net.0[1].1.cursor, (997, 300));
        net.push(0, -2000, 0);
        assert_eq!(net.modes(), [Mode::Local, Mode::Local, Mode::Local]);
        assert_eq!(net.0[0].1.cursor, (997, 300));
        assert!(net.0.iter().all(|(core, _)| core.active == "A"));
    }

    #[test]
    fn a_drag_can_go_two_pcs_far_and_come_all_the_way_back() {
        let mut net = row();
        net.button(0, true);
        net.push(0, 600, 0);
        assert_eq!(net.modes()[0], Mode::Local);
        net.lift(0, files("A"));
        assert_eq!(net.modes()[0], remote("B"));
        assert_eq!(net.0[1].1.drag, Some(files("A")));
        net.push(0, 2000, 0);
        assert_eq!((net.0[1].1.drag.clone(), net.0[2].1.drag.clone()), (None, Some(files("A"))));
        assert!(net.0[1].1.down.is_empty());
        net.push(0, -100, 0);
        net.push(0, -2000, 0);
        assert_eq!(net.modes()[0], Mode::Local);
        assert_eq!(net.0[0].1.drag, Some(files("A")));
        // Still held, so it can leave once more, and the release drops it over there.
        net.push(0, 100, 0);
        assert_eq!((net.0[0].1.drag.clone(), net.0[1].1.drag.clone()), (None, Some(files("A"))));
        net.button(0, false);
        assert!(net.0[1].1.acts.ends_with(&[Act::Button(0, false)]));
        assert!(net.0.iter().all(|(_, pc)| pc.down.is_empty()));
    }

    #[test]
    fn a_drag_from_the_controlled_pc_reaches_both_sides() {
        for (push, target) in [(-2000, 0), (2000, 2)] {
            let mut net = row();
            net.push(0, 600, 0);
            net.push(0, 300, 0);
            net.button(0, true);
            assert_eq!(net.0[1].1.down, [0]);
            net.push(0, push, 0);
            net.lift(1, files("B"));
            assert_eq!(net.0[target].1.drag, Some(files("B")));
            assert!(net.0[1].1.down.is_empty());
            net.button(0, false);
            assert!(net.0.iter().all(|(_, pc)| pc.down.is_empty()));
        }
    }

    #[test]
    fn held_keys_never_get_stuck() {
        let mut net = row();
        net.key(0, 0xA2, true);
        net.push(0, 600, 0);
        // Pressed here, so released here.
        assert!(!net.key(0, 0xA2, false));
        assert!(net.key(0, 0x41, true));
        assert_eq!(net.0[1].1.keys, [0x41]);
        net.push(0, 2000, 0);
        assert!(net.0[1].1.keys.is_empty());
        assert!(net.key(0, 0x41, false));
        net.key(0, 0x42, true);
        let (core, pc) = &mut net.0[2];
        pc.online.retain(|p| *p != "A");
        core.peer_lost(pc, "A");
        assert!(pc.keys.is_empty());
        assert_eq!(core.mode, Mode::Local);
    }

    #[test]
    fn hotkeys_switch_jump_and_pause() {
        let mut net = row();
        net.0[0].1.settings.set("jump_keys", "C=Ctrl+Alt+3").unwrap();
        net.0[0].1.settings.set("pause_key", "F9").unwrap();
        net.key(0, 0xA2, true);
        net.key(0, 0xA4, true);
        assert!(net.key(0, 0x33, true));
        assert_eq!(net.modes(), [remote("C"), Mode::Local, controlled("A")]);
        assert!(net.key(0, 0x33, true) && net.key(0, 0x33, false));
        assert!(net.0[2].1.keys.is_empty());
        for expected in [Mode::Local, remote("C")] {
            assert!(net.key(0, 0x08, true) && net.key(0, 0x08, false));
            assert_eq!(net.modes()[0], expected);
        }
        net.key(0, 0x08, true);
        assert!(net.key(0, 0x78, true));
        net.push(0, 900, 0);
        assert_eq!(net.modes()[0], Mode::Local);
    }

    #[test]
    fn edge_rules_are_respected() {
        let crosses = |change: fn(&mut Pc)| {
            let mut net = row();
            change(&mut net.0[0].1);
            net.push(0, 600, 0)
        };
        assert!(crosses(|_| {}));
        assert!(!crosses(|pc| pc.settings.edge_switching = false));
        assert!(!crosses(|pc| pc.blocked = true));
        assert!(!crosses(|pc| pc.online = vec!["C"]));
        assert!(!crosses(|pc| pc.settings.set("edge_modifier", "Ctrl").unwrap()));
        assert!(!crosses(|pc| (pc.cursor.1, pc.settings.skip_corners) = (5, true)));
        let mut net = row();
        net.0[0].1.settings.set("edge_delay", "200").unwrap();
        assert!(!net.push(0, 600, 0));
        net.0[0].1.now += Duration::from_millis(250);
        assert!(net.push(0, 5, 0));
    }

    #[test]
    fn conflicts_leave_one_controller() {
        // A and B cross into each other at the same moment.
        let mut net = row();
        for (i, dx) in [(0, 600), (1, -600)] {
            let (core, pc) = &mut net.0[i];
            core.mouse(pc, Mouse::Move((500 + dx, 500)));
        }
        net.settle();
        assert_eq!(net.modes(), [remote("B"), controlled("A"), Mode::Local]);
        // C takes B over; A gets its cursor back.
        net.push(2, -600, 0);
        assert_eq!(net.modes(), [Mode::Local, controlled("C"), remote("B")]);
        // B locks itself; C gets its cursor back.
        let (core, pc) = &mut net.0[1];
        core.locked(pc);
        net.settle();
        assert_eq!(net.modes(), [Mode::Local, Mode::Local, Mode::Local]);
    }

    #[test]
    fn an_unreachable_pc_bounces_the_cursor() {
        let mut net = row();
        net.push(0, 600, 0);
        net.0[0].1.online = vec!["B"];
        net.push(0, 2000, 0);
        assert_eq!(net.modes(), [remote("B"), controlled("A"), Mode::Local]);
        assert_eq!(net.0[1].1.cursor, (997, 500));
    }

    #[test]
    fn protected_screens_hand_control_back() {
        let mut net = row();
        net.push(0, 600, 0);
        // The cursor was moved by the agent meanwhile.
        net.0[1].1.cursor = (300, 300);
        let (core, pc) = &mut net.0[0];
        core.resync(pc, "B");
        net.settle();
        net.push(0, 10, 0);
        assert_eq!(net.0[1].1.cursor, (310, 300));
        // Only the side that faces us leads back.
        let (core, pc) = &mut net.0[0];
        core.guard_out(pc, "B", Edge::Top, 0.5);
        assert_eq!(core.mode, remote("B"));
        core.guard_out(pc, "B", Edge::Left, 0.25);
        net.settle();
        assert_eq!(net.modes(), [Mode::Local, Mode::Local, Mode::Local]);
        assert_eq!(net.0[0].1.cursor, (997, 250));
        // Glide starts over there after the user signed in through the login screen.
        net.push(0, 600, 0);
        net.0[1].0 = Core::new();
        let (core, pc) = &mut net.0[0];
        core.resync(pc, "B");
        net.settle();
        assert_eq!(net.modes()[1], controlled("A"));
    }

    #[test]
    fn protected_screens_lead_on_to_a_third_pc() {
        let mut net = row();
        net.push(0, 600, 0);
        let out = |net: &mut Net, edge| {
            let (core, pc) = &mut net.0[0];
            core.guard_out(pc, "B", edge, 0.25);
            net.settle();
        };
        out(&mut net, Edge::Bottom);
        assert_eq!(net.modes(), [remote("B"), controlled("A"), Mode::Local], "no PC there");
        out(&mut net, Edge::Right);
        assert_eq!(net.modes(), [remote("C"), Mode::Local, controlled("A")]);
        assert_eq!(net.0[2].1.cursor, (2, 250));
        net.push(0, -100, 0);
        assert_eq!(net.modes(), [remote("B"), controlled("A"), Mode::Local], "and back");
    }

    /// With an administrator window in front, the keys themselves are never seen.
    #[test]
    fn shortcuts_reported_by_windows_work_without_the_keys() {
        let mut net = row();
        net.0[0].1.settings.set("jump_keys", "C=Ctrl+Alt+3").unwrap();
        let s = net.0[0].1.settings.clone();
        for (key, expected) in [(s.switch_key.unwrap(), remote("B")), (s.switch_key.unwrap(), Mode::Local), (s.jump_keys[0].1, remote("C"))] {
            let (core, pc) = &mut net.0[0];
            core.shortcut(pc, key);
            net.settle();
            assert_eq!(net.modes()[0], expected);
        }
    }

    #[test]
    fn touchpad_scrolling_arrives_in_both_directions() {
        for (smooth, expected) in [("yes", vec![(40, false), (-50, true), (40, false), (40, false), (-50, true), (-50, true)]), ("no", vec![(120, false), (-120, true)])] {
            let mut net = row();
            net.0[0].1.settings.set("smooth_scroll", smooth).unwrap();
            net.push(0, 600, 0);
            for (delta, horizontal) in [(40, false), (-50, true), (40, false), (40, false), (-50, true), (-50, true)] {
                let (core, pc) = &mut net.0[0];
                assert!(core.mouse(pc, Mouse::Wheel(delta, horizontal)));
                net.settle();
            }
            let wheel = |a: &Act| if let Act::Wheel(d, h) = a { Some((*d, *h)) } else { None };
            assert_eq!(net.0[1].1.acts.iter().filter_map(wheel).collect::<Vec<_>>(), expected);
        }
    }

    /// Ctrl+Shift+Esc opens Task Manager, and Windows never tells us that the keys went up.
    #[test]
    fn keys_released_out_of_sight_do_not_stay_here() {
        let mut net = row();
        for vk in [0xA2, 0xA0, 0x1B] {
            assert!(!net.key(0, vk, true));
        }
        net.0[0].1.held.clear();
        net.push(0, 600, 0);
        for vk in [0xA2, 0xA0, 0x0D] {
            net.key(0, vk, true);
        }
        assert_eq!(net.0[1].1.keys, [0xA2, 0xA0, 0x0D], "the other PC gets Ctrl+Shift+Enter");
        // Released behind an administrator prompt on this PC: nothing stays held over there.
        let (core, pc) = &mut net.0[0];
        core.regained(pc);
        net.settle();
        assert!(net.0[1].1.keys.is_empty());
        assert!(net.key(0, 0xA2, true), "and the next press goes there again");
        assert_eq!(net.0[1].1.keys, [0xA2]);
    }

    #[test]
    fn coming_home_moves_the_cursor_before_giving_the_focus_back() {
        let mut net = row();
        net.push(0, 600, 0);
        net.0[0].1.acts.clear();
        net.push(0, -100, 0);
        assert_eq!(net.0[0].0.mode, Mode::Local);
        assert!(matches!(net.0[0].1.acts[..2], [Act::Warp((997, _)), Act::Hide]), "{:?}", net.0[0].1.acts);
    }

    #[test]
    fn movements_from_before_a_jump_are_dropped() {
        let mut net = row();
        let moved = |net: &mut Net, at| {
            let (core, pc) = &mut net.0[0];
            let kept = core.mouse(pc, Mouse::Move(at));
            net.settle();
            kept
        };
        net.0[0].1.cursor = (990, 500);
        net.push(0, 20, 0);
        let there = net.0[1].1.cursor;
        assert!(moved(&mut net, (995, 500)));
        assert_eq!(net.0[1].1.cursor, there, "no leap on the other PC");
        net.push(0, -30, 0);
        assert_eq!((net.0[0].0.mode.clone(), net.0[0].1.cursor), (Mode::Local, (997, 500)));
        assert!(moved(&mut net, (495, 500)), "would put the cursor back mid-screen");
        assert!(!moved(&mut net, (990, 500)));
        assert!(!moved(&mut net, (400, 500)), "later movements are free");
    }

    #[test]
    fn reach_is_an_edge_with_a_pc_behind_it() {
        let mut net = row();
        let reach = |net: &Net| net.0[0].0.reach(&net.0[0].1);
        for (at, expected) in [((500, 500), Reach::Nothing), ((999, 500), Reach::Edge(Edge::Right)), ((998, 500), Reach::Nothing), ((0, 500), Reach::Nothing)] {
            net.0[0].1.cursor = at;
            assert_eq!(reach(&net), expected);
        }
        net.0[0].1.cursor = (999, 500);
        net.0[0].0.paused = true;
        assert_eq!(reach(&net), Reach::Nothing);
        net.0[0].0.paused = false;
        net.push(0, 5, 0);
        assert_eq!(reach(&net), Reach::Away);
    }

    #[test]
    fn slow_speeds_do_not_lose_movement() {
        let mut net = row();
        net.0[0].1.settings.set("cursor_speed", "30").unwrap();
        net.push(0, 600, 0);
        for _ in 0..100 {
            net.push(0, 1, 0);
        }
        assert_eq!(net.0[1].1.cursor.0, 32);
    }

    #[test]
    fn edges_map_to_the_matching_point() {
        let desk = Area { left: -1920, top: 0, right: 2560, bottom: 1440 };
        for edge in EDGES {
            for frac in [0.0, 0.5, 1.0, f32::NAN, 9.0] {
                let p = edge.point(desk, frac);
                assert!(EDGES.iter().all(|e| !e.crossed(desk, p)));
            }
            assert!((edge.frac(desk, edge.point(desk, 0.25)) - 0.25).abs() < 0.001);
        }
    }
}
