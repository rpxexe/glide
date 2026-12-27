//! Settings: a commented text file that is applied as soon as it changes.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

pub trait Value: Sized {
    fn parse(text: &str) -> Result<Self, String>;
    fn show(&self) -> String;
}

impl Value for bool {
    fn parse(text: &str) -> Result<Self, String> {
        match text.to_ascii_lowercase().as_str() {
            "yes" => Ok(true),
            "no" => Ok(false),
            _ => Err("use yes or no".into()),
        }
    }
    fn show(&self) -> String {
        if *self { "yes" } else { "no" }.into()
    }
}

impl Value for String {
    fn parse(text: &str) -> Result<Self, String> {
        Ok(text.into())
    }
    fn show(&self) -> String {
        self.clone()
    }
}

/// Comma-separated.
impl Value for Vec<String> {
    fn parse(text: &str) -> Result<Self, String> {
        Ok(text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
    }
    fn show(&self) -> String {
        self.join(", ")
    }
}

/// A whole number within fixed limits.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Num<const MIN: u32, const MAX: u32>(pub u32);

impl<const MIN: u32, const MAX: u32> Value for Num<MIN, MAX> {
    fn parse(text: &str) -> Result<Self, String> {
        match text.parse() {
            Ok(n) if (MIN..=MAX).contains(&n) => Ok(Num(n)),
            _ => Err(format!("use a whole number from {MIN} to {MAX}")),
        }
    }
    fn show(&self) -> String {
        self.0.to_string()
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl Mods {
    fn add(&mut self, name: &str) -> bool {
        match name.to_ascii_lowercase().as_str() {
            "ctrl" => self.ctrl = true,
            "alt" => self.alt = true,
            "shift" => self.shift = true,
            "win" => self.win = true,
            _ => return false,
        }
        true
    }

    fn names(self) -> Vec<String> {
        [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.win, "Win")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, name)| name.to_string())
            .collect()
    }
}

/// Modifier keys that must be held; empty means none.
impl Value for Mods {
    fn parse(text: &str) -> Result<Self, String> {
        let mut mods = Mods::default();
        for part in text.split('+').map(str::trim).filter(|p| !p.is_empty()) {
            if !mods.add(part) {
                return Err(format!("\"{part}\" is not one of Ctrl, Alt, Shift, Win"));
            }
        }
        Ok(mods)
    }
    fn show(&self) -> String {
        self.names().join("+")
    }
}

const KEYS: [(&str, u8); 16] = [
    ("Backspace", 0x08), ("Tab", 0x09), ("Enter", 0x0D), ("Pause", 0x13), ("Space", 0x20), ("PageUp", 0x21),
    ("PageDown", 0x22), ("End", 0x23), ("Home", 0x24), ("Left", 0x25), ("Up", 0x26), ("Right", 0x27), ("Down", 0x28),
    ("Insert", 0x2D), ("Delete", 0x2E), ("ScrollLock", 0x91),
];

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Hotkey {
    pub mods: Mods,
    pub vk: u8,
}

/// The written form of a pressed combination, or why it cannot be a shortcut.
pub fn keys_text(mods: Mods, vk: u8) -> Result<String, &'static str> {
    let text = Some(Hotkey { mods, vk }).show();
    match <Option<Hotkey> as Value>::parse(&text) {
        Ok(Some(hotkey)) if hotkey == (Hotkey { mods, vk }) => Ok(text),
        _ if mods == Mods::default() => Err("Hold Ctrl or Alt as well"),
        _ => Err("This key cannot be used"),
    }
}

/// Empty turns the hotkey off.
impl Value for Option<Hotkey> {
    fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty() {
            return Ok(None);
        }
        let (mut mods, mut vk) = (Mods::default(), None);
        for part in text.split('+').map(str::trim) {
            if mods.add(part) {
                continue;
            }
            let upper = part.to_ascii_uppercase();
            let bytes = upper.as_bytes();
            let code = match bytes {
                [c] if c.is_ascii_alphanumeric() => Some(*c),
                [b'F', digits @ ..] => match std::str::from_utf8(digits).ok().and_then(|d| d.parse::<u8>().ok()) {
                    Some(n @ 1..=24) => Some(0x6F + n),
                    _ => None,
                },
                _ => KEYS.iter().find(|(name, _)| name.eq_ignore_ascii_case(part)).map(|k| k.1),
            };
            if vk.is_some() || code.is_none() {
                return Err(format!("\"{text}\" is not a key combination such as Ctrl+Alt+F1"));
            }
            vk = code;
        }
        let vk = vk.ok_or("add a key after the modifiers")?;
        let function_key = (0x70..=0x87).contains(&vk) || vk == 0x13 || vk == 0x91;
        if mods == Mods::default() && !function_key {
            return Err("add Ctrl, Alt, Shift or Win, otherwise the key could not be typed any more".into());
        }
        Ok(Some(Hotkey { mods, vk }))
    }
    fn show(&self) -> String {
        let Some(hotkey) = self else { return String::new() };
        let key = match hotkey.vk {
            vk @ 0x70..=0x87 => format!("F{}", vk - 0x6F),
            vk if vk.is_ascii_alphanumeric() => (vk as char).to_string(),
            vk => KEYS.iter().find(|k| k.1 == vk).map_or(String::new(), |k| k.0.into()),
        };
        let mut parts = hotkey.mods.names();
        parts.push(key);
        parts.join("+")
    }
}

/// PC name to hotkey, written as `OFFICE=Ctrl+Alt+1, LAPTOP=Ctrl+Alt+2`.
impl Value for Vec<(String, Hotkey)> {
    fn parse(text: &str) -> Result<Self, String> {
        let mut jumps = Vec::new();
        for part in <Vec<String> as Value>::parse(text)? {
            let (name, key) = part.split_once('=').ok_or("write each one as NAME=Ctrl+Alt+1")?;
            let key = <Option<Hotkey> as Value>::parse(key.trim())?.ok_or("a key is missing after =")?;
            jumps.push((name.trim().to_string(), key));
        }
        Ok(jumps)
    }
    fn show(&self) -> String {
        self.iter().map(|(name, key)| format!("{name}={}", Some(*key).show())).collect::<Vec<_>>().join(", ")
    }
}

macro_rules! settings {
    ($($section:literal { $($(#[doc = $doc:literal])* $name:ident: $type:ty = $default:expr;)* })*) => {
        #[derive(Clone, PartialEq, Debug)]
        pub struct Settings { $($($(#[doc = $doc])* pub $name: $type,)*)* }

        impl Default for Settings {
            fn default() -> Self { Settings { $($($name: $default,)*)* } }
        }

        impl Settings {
            pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
                match key {
                    $($(stringify!($name) => self.$name = Value::parse(value.trim())?,)*)*
                    _ => return Err("unknown setting".into()),
                }
                Ok(())
            }

            pub fn show(&self, key: &str) -> String {
                match key {
                    $($(stringify!($name) => self.$name.show(),)*)*
                    _ => String::new(),
                }
            }

            fn to_text(&self) -> String {
                let mut text = String::from("# Glide settings. Changes apply as soon as the file is saved.\n");
                $(
                    let _ = write!(text, "\n## {}\n", $section);
                    $(
                        $(let _ = writeln!(text, "#{}", $doc);)*
                        let _ = writeln!(text, "{} = {}", stringify!($name), self.$name.show());
                    )*
                )*
                text
            }
        }
    };
}

settings! {
    "PCs" {
        /// Name the other PCs know this one by. Empty uses the Windows computer name.
        name: String = String::new();
        /// PC on each side of this screen, by name.
        left: String = String::new();
        right: String = String::new();
        top: String = String::new();
        bottom: String = String::new();
        /// Find paired PCs on the local network by themselves.
        discovery: bool = true;
        /// Addresses to connect to when discovery cannot reach them, such as 192.168.1.20.
        addresses: Vec<String> = Vec::new();
        /// Network port, the same on every PC. The only setting that needs a restart.
        port: Num<1024, 65535> = Num(24810);
        /// Start Glide when you sign in to Windows.
        autostart: bool = false;
    }
    "Switching" {
        /// Cross to another PC by pushing the cursor through the screen edge.
        edge_switching: bool = true;
        /// How long to push against the edge first, in milliseconds.
        edge_delay: Num<0, 2000> = Num(0);
        /// Only cross while these are held, such as Ctrl or Ctrl+Shift.
        edge_modifier: Mods = Mods::default();
        /// Do not cross in the outer corners of the screen.
        skip_corners: bool = false;
        /// Do not cross while a full-screen program is in front.
        skip_fullscreen: bool = true;
        /// Do not cross while one of these programs is in front, such as game.exe.
        skip_programs: Vec<String> = Vec::new();
        /// Moves the cursor to the other PC and back.
        switch_key: Option<Hotkey> = Some(Hotkey { mods: Mods { ctrl: true, alt: true, shift: false, win: false }, vk: 0x08 });
        /// Turns edge switching off and on again.
        pause_key: Option<Hotkey> = None;
        /// Locks every connected PC.
        lock_key: Option<Hotkey> = None;
        /// Sends Ctrl+Alt+Del to the PC you control, if it allows control of its protected screens.
        secure_key: Option<Hotkey> = Some(Hotkey { mods: Mods { ctrl: true, alt: true, shift: false, win: false }, vk: 0x23 });
        /// Jump straight to a PC: NAME=Ctrl+Alt+1, OTHER=Ctrl+Alt+2.
        jump_keys: Vec<(String, Hotkey)> = Vec::new();
    }
    "Mouse" {
        /// Cursor speed on the other PCs, in percent.
        cursor_speed: Num<10, 500> = Num(100);
        /// Scroll speed on the other PCs, in percent.
        scroll_speed: Num<10, 1000> = Num(100);
        /// Reverse the scroll direction on the other PCs.
        reverse_scroll: bool = false;
        /// Pass on the fine steps of a touchpad. Turn off if a program on the other PC scrolls too far or in jumps.
        smooth_scroll: bool = true;
    }
    "Sharing" {
        /// Share copied text, images and files.
        clipboard: bool = true;
        /// Drag files and text to other PCs.
        drag_drop: bool = true;
        /// Give the PC you switch to the same Caps Lock, Num Lock and Scroll Lock state.
        sync_lock_keys: bool = true;
    }
    "Together" {
        /// Lock this PC when another PC is locked.
        follow_lock: bool = false;
        /// Start and stop the screensaver together with the other PCs.
        follow_screensaver: bool = false;
        /// Shut this PC down when another PC shuts down. A 30 second warning lets you cancel.
        follow_shutdown: bool = false;
        /// Darken this screen while the cursor is on another PC, in percent. 0 is off.
        dim: Num<0, 90> = Num(0);
        /// Lower the monitor's own brightness instead of drawing a dark layer. Needs a DDC/CI monitor.
        dim_backlight: bool = false;
        /// Monitor input to select when the cursor comes to this PC. 0 is off. Often 15 is DisplayPort 1 and 17 is HDMI 1.
        monitor_input: Num<0, 255> = Num(0);
    }
    "Updates" {
        /// Look for newer signed versions on paired PCs, and at the address below.
        updates: bool = true;
        /// Web folder that holds glide.exe and glide.sig, starting with https://. Empty asks paired PCs only.
        update_url: String = String::new();
    }
}

impl Settings {
    pub fn edges(&self) -> [&String; 4] {
        [&self.left, &self.right, &self.top, &self.bottom]
    }

    pub fn edges_mut(&mut self) -> [&mut String; 4] {
        [&mut self.left, &mut self.right, &mut self.top, &mut self.bottom]
    }

    /// Applies the file's text over `self`; lines that make no sense are reported and skipped.
    fn read(&mut self, text: &str) -> Vec<String> {
        let mut problems = Vec::new();
        for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let result = match line.split_once('=') {
                Some((key, value)) => self.set(key.trim(), value).map_err(|e| format!("{}: {e}", key.trim())),
                None => Err("expected name = value".into()),
            };
            if let Err(e) = result {
                problems.push(format!("settings line {}: {e}", number + 1));
            }
        }
        problems
    }
}

static DIR: OnceLock<PathBuf> = OnceLock::new();
static CURRENT: RwLock<Option<Arc<Settings>>> = RwLock::new(None);
/// Held across read-modify-write, with the time of the file version already applied.
static FILE: Mutex<Option<SystemTime>> = Mutex::new(None);

pub fn dir() -> &'static Path {
    DIR.get().expect("settings folder")
}

pub fn file() -> PathBuf {
    dir().join("settings.txt")
}

pub fn get() -> Arc<Settings> {
    CURRENT.read().unwrap().clone().unwrap_or_default()
}

pub fn my_name() -> String {
    let name = get().name.clone();
    if name.is_empty() { std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into()) } else { name }
}

fn modified() -> Option<SystemTime> {
    std::fs::metadata(file()).and_then(|m| m.modified()).ok()
}

/// Loads the settings, creating the file on first use, and watches it. `changed` gets old and new.
pub fn init(folder: PathBuf, changed: fn(&Settings, &Settings)) -> std::io::Result<()> {
    std::fs::create_dir_all(&folder)?;
    let _ = DIR.set(folder);
    crate::log::init();
    match std::fs::read_to_string(file()) {
        Ok(text) => {
            let mut settings = Settings::default();
            settings.read(&text).iter().for_each(|p| crate::log!("{p}"));
            *CURRENT.write().unwrap() = Some(Arc::new(settings));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_file(&Settings::default())?;
        }
        Err(e) => return Err(e),
    }
    *FILE.lock().unwrap() = modified();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        let mut seen = FILE.lock().unwrap();
        let now = modified();
        if now.is_none() || now == *seen {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file()) else { continue };
        *seen = now;
        let old = get();
        // A bad line keeps its previous value, but a removed line goes back to the default.
        let mut new = Settings::default();
        for problem in new.read(&text) {
            crate::log!("{problem}");
        }
        publish(&old, new, changed, seen);
    });
    Ok(())
}

fn publish(old: &Settings, new: Settings, changed: fn(&Settings, &Settings), guard: std::sync::MutexGuard<Option<SystemTime>>) {
    let new = Arc::new(new);
    *CURRENT.write().unwrap() = Some(new.clone());
    drop(guard);
    if *old != *new {
        changed(old, &new);
    }
}

fn write_file(settings: &Settings) -> std::io::Result<()> {
    // Written beside and renamed, so a crash cannot leave half a file.
    let temporary = dir().join("settings.tmp");
    std::fs::write(&temporary, settings.to_text())?;
    std::fs::rename(&temporary, file())
}

/// Changes settings from inside the program.
pub fn update(change: impl FnOnce(&mut Settings), changed: fn(&Settings, &Settings)) -> std::io::Result<()> {
    let mut seen = FILE.lock().unwrap();
    let old = get();
    let mut new = (*old).clone();
    change(&mut new);
    if new == *old {
        return Ok(());
    }
    write_file(&new)?;
    *seen = modified();
    publish(&old, new, changed, seen);
    Ok(())
}

/// Every key, for checking that the settings window and the file agree.
#[cfg(test)]
pub fn keys() -> Vec<String> {
    let text = Settings::default().to_text();
    text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(" =")).map(|(k, _)| k.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_round_trips_and_skips_bad_lines() {
        let mut settings = Settings::default();
        for (key, value) in [
            ("right", "OFFICE"), ("skip_programs", "a.exe, b.exe"), ("edge_modifier", "ctrl+Shift"), ("dim", "40"),
            ("jump_keys", "OFFICE=Ctrl+Alt+1, LAPTOP=Win+F13"), ("pause_key", "ScrollLock"), ("switch_key", ""),
        ] {
            settings.set(key, value).unwrap();
        }
        let mut again = Settings::default();
        assert!(again.read(&settings.to_text()).is_empty());
        assert_eq!(again, settings);
        assert_eq!(again.show("jump_keys"), "OFFICE=Ctrl+Alt+1, LAPTOP=Win+F13");

        let mut partly = Settings::default();
        assert_eq!(partly.read("\u{feff}dim = 95\nnonsense\nwhat = 1\nright = X\n").len(), 3);
        assert_eq!((partly.dim, partly.right.as_str()), (Num(0), "X"));
    }

    #[test]
    fn pressed_keys_become_text() {
        let ctrl = Mods { ctrl: true, ..Default::default() };
        assert_eq!(keys_text(ctrl, 0x41).as_deref(), Ok("Ctrl+A"));
        assert_eq!(keys_text(Mods::default(), 0x78).as_deref(), Ok("F9"));
        assert!(keys_text(Mods::default(), 0x41).is_err() && keys_text(ctrl, 0xFF).is_err());
    }

    #[test]
    fn hotkeys_that_would_block_typing_are_refused() {
        for bad in ["A", "Ctrl", "Ctrl+", "Ctrl+A+B", "Ctrl+Nope", "F25", "Backspace"] {
            assert!(<Option<Hotkey> as Value>::parse(bad).is_err(), "{bad}");
        }
        for good in ["", "F1", "Pause", "ctrl+alt+backspace", "Win+0"] {
            assert!(<Option<Hotkey> as Value>::parse(good).is_ok(), "{good}");
        }
    }
}
