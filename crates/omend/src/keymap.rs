//! Keys somebody chose something else for (omen_core::keys::KeyMap).
//!
//! The keyboard is never grabbed. A grab is the usual way to remap keys in
//! user space, and it puts a program between the keyboard and everything
//! else: when that program hangs, the keyboard is gone. Here the kernel's own
//! keymap does the work, set through the event device the way udev sets it
//! from hwdb. A key that becomes another key needs nothing more. A key with a
//! shortcut or a sequence is made to send one of the kernel's macro keycodes,
//! which nothing else reacts to, and this answers those by typing on a
//! virtual keyboard. If omend dies, the keys with macros do nothing and every
//! other key works as before.
//!
//! The keyboard is only read while there is a macro to wait for.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use log::{debug, info};

use omen_core::keys::{self, Action, KeyMap, Resolved, Step};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const EVENT_SIZE: usize = 24;

/// linux/input.h: _IOR / _IOW('E', 0x04, unsigned int[2]), a scancode and the
/// keycode it gives. The pair udev's keyboard builtin uses.
const EVIOCGKEYCODE: u64 = 0x8008_4504;
const EVIOCSKEYCODE: u64 = 0x4008_4504;
/// linux/uinput.h.
const UI_DEV_CREATE: u64 = 0x5501;
const UI_DEV_SETUP: u64 = 0x405c_5503;
const UI_SET_EVBIT: u64 = 0x4004_5564;
const UI_SET_KEYBIT: u64 = 0x4004_5565;
/// struct uinput_setup: an input_id of four u16, 80 bytes of name, a u32.
const UINPUT_SETUP: usize = 92;
const BUS_VIRTUAL: u16 = 0x06;

/// Between a key going down and up, and between two steps: a program that
/// reads the keyboard once a frame has to see both.
const STEP_GAP: Duration = Duration::from_millis(15);

/// How often the keymap is compared with the wanted one. The kernel makes a
/// new keyboard, with its own keymap, when the driver is bound again.
const CHECK_EVERY: Duration = Duration::from_secs(30);

fn ioctl(file: &File, request: u64, arg: *mut u8) -> std::io::Result<()> {
    // SAFETY: every caller passes a request together with a buffer of the
    // size that request reads or writes, alive for the call.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_value(file: &File, request: u64, value: u16) -> std::io::Result<()> {
    // SAFETY: these requests take the value itself, not a pointer.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), request as _, libc::c_ulong::from(value)) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Makes a scancode give a keycode. Says whether that was a change.
fn set_key(keyboard: &File, scancode: u32, code: u16) -> std::io::Result<bool> {
    let mut entry = [scancode, 0u32];
    ioctl(keyboard, EVIOCGKEYCODE, entry.as_mut_ptr().cast())?;
    if entry[1] == u32::from(code) {
        return Ok(false);
    }
    entry = [scancode, u32::from(code)];
    ioctl(keyboard, EVIOCSKEYCODE, entry.as_mut_ptr().cast())?;
    Ok(true)
}

fn open_keyboard() -> Result<File, String> {
    let path = keys::keyboard_device().ok_or("no built-in keyboard was found")?;
    File::open(&path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Puts back what every key in the file sends by itself. For the way out,
/// `omend --restore-auto` included.
pub fn restore() {
    let Ok(map) = KeyMap::load(Path::new(keys::MAP_PATH)) else {
        return;
    };
    if map.keys.is_empty() {
        return;
    }
    if let Ok(keyboard) = open_keyboard() {
        for m in &map.keys {
            let _ = set_key(&keyboard, m.scancode, m.code);
        }
    }
}

/// The chosen keys, kept in force.
#[derive(Default)]
pub struct Keys {
    /// When the file was last changed, as last read.
    stamp: Option<SystemTime>,
    wanted: Vec<Resolved>,
    checked: Option<Instant>,
    /// Counts the maps: a listener for an older one ends itself.
    current: Arc<AtomicU64>,
    listener: Option<JoinHandle<()>>,
}

impl Keys {
    /// Called every tick: one stat of the file, and every half minute a look
    /// at the keymap. Returns what went wrong, if anything did.
    pub fn tick(&mut self) -> Result<(), String> {
        let path = Path::new(keys::MAP_PATH);
        let stamp = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let edited = stamp != self.stamp;
        if edited {
            self.stamp = stamp;
            let next = KeyMap::load(path)?.resolve()?;
            self.replace(next)?;
        }
        if self.wanted.is_empty()
            || (!edited && self.checked.is_some_and(|at| at.elapsed() < CHECK_EVERY))
        {
            return Ok(());
        }
        self.checked = Some(Instant::now());

        let keyboard = open_keyboard()?;
        for key in &self.wanted {
            let name = keys::key_name(key.original);
            match set_key(&keyboard, key.scancode, key.sends) {
                Ok(true) => info!("{name} (0x{:x}) -> {:?}", key.scancode, key.action),
                Ok(false) => {}
                Err(e) => return Err(format!("{name} could not be remapped: {e}")),
            }
        }
        if self.wanted.iter().any(|k| k.action.is_macro())
            && self.listener.as_ref().is_none_or(|l| l.is_finished())
        {
            self.listener = Some(self.listen(keyboard)?);
        }
        Ok(())
    }

    /// Takes a new map: keys that are no longer in it go back first.
    fn replace(&mut self, next: Vec<Resolved>) -> Result<(), String> {
        let old = std::mem::replace(&mut self.wanted, next);
        self.current.fetch_add(1, Ordering::SeqCst);
        self.listener = None;
        let gone: Vec<&Resolved> = old
            .iter()
            .filter(|o| !self.wanted.iter().any(|w| w.scancode == o.scancode))
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        let keyboard = open_keyboard()?;
        for key in gone {
            let name = keys::key_name(key.original);
            set_key(&keyboard, key.scancode, key.original)
                .map_err(|e| format!("{name} could not be put back: {e}"))?;
            info!("{name} (0x{:x}) is itself again", key.scancode);
        }
        Ok(())
    }

    fn listen(&self, keyboard: File) -> Result<JoinHandle<()>, String> {
        let macros: Vec<Resolved> = self
            .wanted
            .iter()
            .filter(|k| k.action.is_macro())
            .cloned()
            .collect();
        let typist = Typist::new(&macros).map_err(|e| format!("/dev/uinput: {e}"))?;
        let current = Arc::clone(&self.current);
        let mine = current.load(Ordering::SeqCst);
        std::thread::Builder::new()
            .name("omend-keys".into())
            .spawn(move || {
                let still = || current.load(Ordering::SeqCst) == mine;
                if let Err(e) = answer(keyboard, typist, &macros, still) {
                    debug!("the macro keys stopped: {e}");
                }
            })
            .map_err(|e| format!("could not start the macro thread: {e}"))
    }
}

/// Waits for the macro keycodes and plays what belongs to them, until the
/// keyboard goes away or the map is replaced.
fn answer(
    mut keyboard: File,
    mut typist: Typist,
    macros: &[Resolved],
    still: impl Fn() -> bool,
) -> std::io::Result<()> {
    // The shortcut being held, and by which key.
    let mut held: Option<(u16, &[u16])> = None;
    let mut buf = [0u8; EVENT_SIZE];
    loop {
        keyboard.read_exact(&mut buf)?;
        if !still() {
            // Closing the virtual keyboard releases whatever it held.
            return Ok(());
        }
        let kind = u16::from_ne_bytes([buf[16], buf[17]]);
        let code = u16::from_ne_bytes([buf[18], buf[19]]);
        let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);

        // Events were lost, and the release may be one of them.
        let lost = kind == EV_SYN && code == SYN_DROPPED;
        let released = kind == EV_KEY && value == 0 && held.is_some_and(|(by, _)| by == code);
        if lost || released {
            if let Some((_, chord)) = held.take() {
                typist.up(chord)?;
            }
        }
        if kind != EV_KEY || value != 1 {
            continue;
        }
        let Some(key) = macros.iter().find(|m| m.sends == code) else {
            continue;
        };
        if let Some((_, chord)) = held.take() {
            typist.up(chord)?;
        }
        match &key.action {
            Action::Chord(chord) => {
                typist.down(chord)?;
                held = Some((code, chord));
            }
            Action::Sequence(steps) => {
                for step in steps {
                    match step {
                        Step::Wait(time) => std::thread::sleep(*time),
                        Step::Chord(chord) => {
                            typist.down(chord)?;
                            std::thread::sleep(STEP_GAP);
                            typist.up(chord)?;
                            std::thread::sleep(STEP_GAP);
                        }
                    }
                }
            }
            Action::Off | Action::Key(_) => {}
        }
    }
}

/// A virtual keyboard with only the keys the macros use. It is gone, and its
/// keys are released, when this is dropped.
struct Typist(File);

impl Typist {
    fn new(macros: &[Resolved]) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")?;
        ioctl_value(&file, UI_SET_EVBIT, EV_KEY)?;
        for key in macros {
            let chords: Vec<&Vec<u16>> = match &key.action {
                Action::Chord(chord) => vec![chord],
                Action::Sequence(steps) => steps
                    .iter()
                    .filter_map(|s| match s {
                        Step::Chord(chord) => Some(chord),
                        Step::Wait(_) => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            for code in chords.into_iter().flatten() {
                ioctl_value(&file, UI_SET_KEYBIT, *code)?;
            }
        }
        let mut setup = setup_block("omen-linux-driver macro keys");
        ioctl(&file, UI_DEV_SETUP, setup.as_mut_ptr())?;
        ioctl_value(&file, UI_DEV_CREATE, 0)?;
        Ok(Self(file))
    }

    fn down(&mut self, chord: &[u16]) -> std::io::Result<()> {
        self.send(chord.iter().map(|&c| (c, 1)))
    }

    fn up(&mut self, chord: &[u16]) -> std::io::Result<()> {
        self.send(chord.iter().rev().map(|&c| (c, 0)))
    }

    /// Each key in a report of its own, so a modifier is down before the key
    /// it modifies.
    fn send(&mut self, keys: impl Iterator<Item = (u16, i32)>) -> std::io::Result<()> {
        for (code, value) in keys {
            self.0.write_all(&event(EV_KEY, code, value))?;
            self.0.write_all(&event(EV_SYN, SYN_REPORT, 0))?;
        }
        Ok(())
    }
}

/// struct input_event. The kernel fills the time in.
fn event(kind: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
    let mut buf = [0u8; EVENT_SIZE];
    buf[16..18].copy_from_slice(&kind.to_ne_bytes());
    buf[18..20].copy_from_slice(&code.to_ne_bytes());
    buf[20..24].copy_from_slice(&value.to_ne_bytes());
    buf
}

fn setup_block(name: &str) -> [u8; UINPUT_SETUP] {
    let mut setup = [0u8; UINPUT_SETUP];
    setup[..2].copy_from_slice(&BUS_VIRTUAL.to_ne_bytes());
    let name = &name.as_bytes()[..name.len().min(79)];
    setup[8..8 + name.len()].copy_from_slice(name);
    setup
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_blocks_are_laid_out_as_it_reads_them() {
        let e = event(EV_KEY, 0x290, 1);
        assert_eq!(&e[..16], &[0; 16]);
        assert_eq!(u16::from_ne_bytes([e[18], e[19]]), 0x290);
        let s = setup_block(&"x".repeat(200));
        assert_eq!(s[8..].iter().filter(|b| **b == b'x').count(), 79);
        assert_eq!(s[87], 0);
        // The size is part of the request number.
        assert_eq!((UI_DEV_SETUP >> 16) as usize & 0x3fff, UINPUT_SETUP);
    }
}
