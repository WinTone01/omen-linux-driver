//! Checking what the keyboard's keys actually send, and fixing the ones that
//! send the wrong thing.
//!
//! omen-space installs a blanket hwdb rule for every HP laptop (PrtSc as
//! sysrq, 0xab as F1, and so on) - fixes for boards where those keys were
//! wrong. Applied to a board where they were right, the same rule would break
//! them. So nothing is assumed here: the key is pressed, the scancode and the
//! keycode it produced are read from the keyboard's own event device, and a
//! rule is written only for a key that was measured to be wrong, only for this
//! board.
//!
//! Reading `/dev/input/eventN` needs root or the `input` group. Installing
//! the rule needs root.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Where the rule goes. `90-` so it sorts after systemd's own 60-keyboard.
pub const HWDB_PATH: &str = "/etc/udev/hwdb.d/90-omen-keyboard.hwdb";

const EV_KEY: u16 = 0x01;
const EV_MSC: u16 = 0x04;
const MSC_SCAN: u16 = 0x04;
/// struct input_event on 64-bit: a 16-byte timeval, then type, code, value.
const EVENT_SIZE: usize = 24;
const O_NONBLOCK: i32 = 0o4000;

/// A key worth checking: what to ask for, and what it should produce.
#[derive(Debug, Clone, Copy)]
pub struct Expected {
    pub label: &'static str,
    /// The keycode, as in linux/input-event-codes.h.
    pub code: u16,
    /// Its hwdb name: the KEY_ constant, lower case, without the prefix.
    pub name: &'static str,
    /// A top-row key: asked for on its own and with Fn, because HP's top row
    /// is dual-purpose and which half is the default is a BIOS setting.
    pub top_row: bool,
}

/// The keys other projects have had to remap on HP laptops, plus the ones a
/// wrong map would be most noticed on.
pub const CHECKS: &[Expected] = &[
    Expected {
        label: "Print Screen (PrtSc)",
        code: 99,
        name: "sysrq",
        top_row: false,
    },
    Expected {
        label: "F1",
        code: 59,
        name: "f1",
        top_row: true,
    },
    Expected {
        label: "F12",
        code: 88,
        name: "f12",
        top_row: true,
    },
    Expected {
        label: "Windows (Super)",
        code: 125,
        name: "leftmeta",
        top_row: false,
    },
    Expected {
        label: "Insert",
        code: 110,
        name: "insert",
        top_row: false,
    },
    Expected {
        label: "Delete",
        code: 111,
        name: "delete",
        top_row: false,
    },
];

/// One key press as the keyboard reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Press {
    /// The raw scancode, when the keyboard sent one (AT keyboards do).
    pub scancode: Option<u32>,
    /// The keycode the kernel turned it into.
    pub code: u16,
}

/// The built-in keyboard's event device.
pub fn keyboard_device() -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/bus/input/devices").ok()?;
    for block in text.split("\n\n") {
        if !block.contains("N: Name=\"AT Translated Set 2 keyboard\"") {
            continue;
        }
        let handlers = block.lines().find(|l| l.starts_with("H: Handlers="))?;
        let event = handlers
            .split_whitespace()
            .find(|h| h.starts_with("event"))?;
        return Some(PathBuf::from("/dev/input").join(event));
    }
    None
}

/// An open keyboard, read without blocking so a key that does not exist can
/// be skipped by waiting.
pub struct Keyboard {
    file: std::fs::File,
}

impl Keyboard {
    pub fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)?;
        Ok(Self { file })
    }

    /// Throws away whatever is queued - the Enter that started the command,
    /// the release of the previous key.
    pub fn drain(&mut self) {
        let mut buf = [0u8; EVENT_SIZE * 64];
        while matches!(self.file.read(&mut buf), Ok(n) if n > 0) {}
    }

    /// Everything one key sent, or an empty list if nothing came within
    /// `wait`.
    ///
    /// A list, not the first press: a key can send several. On 8D24 the F1
    /// key sent the Super key's scancode first, and a check that stopped at
    /// the first press concluded "F1 is broken" and wrote a rule turning the
    /// Super key into F1. So once the first press arrives, whatever follows
    /// within a fraction of a second belongs to the same key.
    pub fn next_presses(&mut self, wait: Duration) -> Vec<Press> {
        const SAME_KEY: Duration = Duration::from_millis(300);
        let mut deadline = Instant::now() + wait;
        let mut scancode = None;
        let mut presses = Vec::new();
        let mut buf = [0u8; EVENT_SIZE];
        while Instant::now() < deadline {
            match self.file.read(&mut buf) {
                Ok(EVENT_SIZE) => {
                    let (kind, code, value) = parse_event(&buf);
                    if kind == EV_MSC && code == MSC_SCAN {
                        scancode = Some(value as u32);
                    } else if kind == EV_KEY && value == 1 {
                        if presses.is_empty() {
                            deadline = Instant::now() + SAME_KEY;
                        }
                        presses.push(Press {
                            scancode: scancode.take(),
                            code,
                        });
                    }
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        presses
    }
}

fn parse_event(buf: &[u8; EVENT_SIZE]) -> (u16, u16, i32) {
    let kind = u16::from_ne_bytes([buf[16], buf[17]]);
    let code = u16::from_ne_bytes([buf[18], buf[19]]);
    let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
    (kind, code, value)
}

/// Keys that are never remapped, whatever a check sees: turning one of these
/// into something else breaks every shortcut that uses it. Ctrl, Shift, Alt
/// and Super on both sides, and Fn.
pub const MODIFIERS: &[u16] = &[29, 42, 54, 56, 97, 100, 125, 126, 464];

/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing was pressed in time.
    Skipped,
    /// The expected key was among what was sent. `with` lists anything sent
    /// alongside it - a key that sends a combination is the firmware's
    /// design, not a fault.
    Right { with: Vec<u16> },
    /// The expected key was not sent. `fix` is the scancode to remap, when
    /// there is exactly one ordinary key to remap; `None` when what came was
    /// only modifiers, several keys, or had no scancode.
    Wrong { sent: Vec<u16>, fix: Option<u32> },
}

/// Judges what one key sent against what it should have.
pub fn judge(want: &Expected, presses: &[Press]) -> Verdict {
    if presses.is_empty() {
        return Verdict::Skipped;
    }
    if presses.iter().any(|p| p.code == want.code) {
        return Verdict::Right {
            with: presses
                .iter()
                .map(|p| p.code)
                .filter(|&c| c != want.code)
                .collect(),
        };
    }
    let ordinary: Vec<&Press> = presses
        .iter()
        .filter(|p| !MODIFIERS.contains(&p.code))
        .collect();
    let fix = match ordinary.as_slice() {
        [only] => only.scancode,
        _ => None,
    };
    Verdict::Wrong {
        sent: presses.iter().map(|p| p.code).collect(),
        fix,
    }
}

/// The keys a laptop keyboard is likely to send or be made to send, by their
/// names in linux/input-event-codes.h without the prefix. A letter is the
/// place it has on a US keyboard, which is what a keycode is.
const KEYS: &[(u16, &str)] = &[
    (1, "esc"),
    (2, "1"),
    (3, "2"),
    (4, "3"),
    (5, "4"),
    (6, "5"),
    (7, "6"),
    (8, "7"),
    (9, "8"),
    (10, "9"),
    (11, "0"),
    (12, "minus"),
    (13, "equal"),
    (14, "backspace"),
    (15, "tab"),
    (16, "q"),
    (17, "w"),
    (18, "e"),
    (19, "r"),
    (20, "t"),
    (21, "y"),
    (22, "u"),
    (23, "i"),
    (24, "o"),
    (25, "p"),
    (26, "leftbrace"),
    (27, "rightbrace"),
    (28, "enter"),
    (29, "leftctrl"),
    (30, "a"),
    (31, "s"),
    (32, "d"),
    (33, "f"),
    (34, "g"),
    (35, "h"),
    (36, "j"),
    (37, "k"),
    (38, "l"),
    (39, "semicolon"),
    (40, "apostrophe"),
    (41, "grave"),
    (42, "leftshift"),
    (43, "backslash"),
    (44, "z"),
    (45, "x"),
    (46, "c"),
    (47, "v"),
    (48, "b"),
    (49, "n"),
    (50, "m"),
    (51, "comma"),
    (52, "dot"),
    (53, "slash"),
    (54, "rightshift"),
    (55, "kpasterisk"),
    (56, "leftalt"),
    (57, "space"),
    (58, "capslock"),
    (59, "f1"),
    (60, "f2"),
    (61, "f3"),
    (62, "f4"),
    (63, "f5"),
    (64, "f6"),
    (65, "f7"),
    (66, "f8"),
    (67, "f9"),
    (68, "f10"),
    (69, "numlock"),
    (70, "scrolllock"),
    (71, "kp7"),
    (72, "kp8"),
    (73, "kp9"),
    (74, "kpminus"),
    (75, "kp4"),
    (76, "kp5"),
    (77, "kp6"),
    (78, "kpplus"),
    (79, "kp1"),
    (80, "kp2"),
    (81, "kp3"),
    (82, "kp0"),
    (83, "kpdot"),
    (86, "102nd"),
    (87, "f11"),
    (88, "f12"),
    (96, "kpenter"),
    (97, "rightctrl"),
    (98, "kpslash"),
    (99, "sysrq"),
    (100, "rightalt"),
    (102, "home"),
    (103, "up"),
    (104, "pageup"),
    (105, "left"),
    (106, "right"),
    (107, "end"),
    (108, "down"),
    (109, "pagedown"),
    (110, "insert"),
    (111, "delete"),
    (113, "mute"),
    (114, "volumedown"),
    (115, "volumeup"),
    (119, "pause"),
    (125, "leftmeta"),
    (126, "rightmeta"),
    (127, "compose"),
    (138, "help"),
    (140, "calc"),
    (142, "sleep"),
    (148, "prog1"),
    (149, "prog2"),
    (155, "mail"),
    (158, "back"),
    (159, "forward"),
    (163, "nextsong"),
    (164, "playpause"),
    (165, "previoussong"),
    (166, "stopcd"),
    (172, "homepage"),
    (173, "refresh"),
    (183, "f13"),
    (184, "f14"),
    (185, "f15"),
    (186, "f16"),
    (187, "f17"),
    (188, "f18"),
    (189, "f19"),
    (190, "f20"),
    (191, "f21"),
    (192, "f22"),
    (193, "f23"),
    (194, "f24"),
    (224, "brightnessdown"),
    (225, "brightnessup"),
    (227, "switchvideomode"),
    (228, "kbdillumtoggle"),
    (238, "wlan"),
    (247, "rfkill"),
    (248, "micmute"),
    (464, "fn"),
];

/// Shorter names for what a shortcut is usually written with.
const ALIASES: &[(&str, u16)] = &[
    ("ctrl", 29),
    ("shift", 42),
    ("alt", 56),
    ("altgr", 100),
    ("super", 125),
    ("meta", 125),
    ("win", 125),
    ("escape", 1),
    ("return", 28),
    ("del", 111),
    ("printscreen", 99),
];

/// A key's name for a report; one not in [`KEYS`] is shown by number.
pub fn key_name(code: u16) -> String {
    KEYS.iter()
        .find(|(c, _)| *c == code)
        .map(|(_, name)| (*name).to_owned())
        .unwrap_or_else(|| format!("keycode {code}"))
}

/// The keycode for a name, long or short.
pub fn key_code(name: &str) -> Option<u16> {
    let name = name.to_ascii_lowercase();
    KEYS.iter()
        .find(|(_, n)| *n == name)
        .map(|(c, _)| *c)
        .or_else(|| ALIASES.iter().find(|(n, _)| *n == name).map(|(_, c)| *c))
}

/// What a key sent, for a report: "leftmeta(0xdb) + p(0x19)".
pub fn describe(presses: &[Press]) -> String {
    presses
        .iter()
        .map(|p| match p.scancode {
            Some(s) => format!("{}(0x{s:x})", key_name(p.code)),
            None => key_name(p.code),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Why a key that sent nothing may not be broken, when there is a known
/// reason. On 8D24 Fn+F12 is the Windows-key lock: the firmware swallows the
/// key while it is on and sends no event for the toggle itself, so a silent
/// Windows key looks exactly like a dead one.
pub fn silent_hint(want: &Expected) -> Option<&'static str> {
    match want.code {
        125 => Some("the Windows-key lock may be on - Fn+F12 toggles it on this board"),
        88 => Some("with Fn this is the Windows-key lock on this board, which sends nothing"),
        _ => None,
    }
}

/// A remap for one key: this scancode should produce this key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub scancode: u32,
    pub name: &'static str,
    pub label: &'static str,
}

/// The hwdb rule for a set of fixes, matched to this board only.
///
/// The match uses the board name from DMI (`rn`), not the product family: the
/// point is not to change anything on a machine nobody measured.
pub fn hwdb_rule(board: &str, fixes: &[Fix]) -> String {
    let mut out = String::from(
        "# Written by 'omenctl keys check' from keys pressed on this machine.\n\
         # Remove this file to undo it; see docs/usage.md.\n",
    );
    out.push_str(&format!("evdev:atkbd:dmi:*:svnHP:*:rn{board}:*\n"));
    for fix in fixes {
        out.push_str(&format!(
            " KEYBOARD_KEY_{:x}={}    # {}\n",
            fix.scancode, fix.name, fix.label
        ));
    }
    out
}

/// Puts the built-in keyboard's keymap back to the driver's defaults, and
/// lets udev apply what hwdb says on top.
///
/// Needed because udev only ever *adds* mappings. Removing a rule and
/// re-triggering does not undo the one it set: the kernel keeps the old
/// keycode until the device is created again. The first version of this
/// check left the Super key sending F1 after `keys reset` for exactly that
/// reason. Unbinding and re-binding atkbd creates the device again. The
/// keyboard is gone for a moment, which is harmless. Root only.
pub fn reset_keymap() -> std::io::Result<()> {
    let driver = std::path::Path::new("/sys/bus/serio/drivers/atkbd");
    for entry in std::fs::read_dir(driver)?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("serio") {
            continue;
        }
        std::fs::write(driver.join("unbind"), name)?;
        std::fs::write(driver.join("bind"), name)?;
    }
    Ok(())
}

// --- keys somebody chose something else for ---

/// Where the chosen keys are kept. A file of its own, written by root only:
/// what a key types is not something every member of the `omen` group should
/// be able to set for whoever is at the keyboard, and everything in
/// omend.toml can be set through the socket.
pub const MAP_PATH: &str = "/etc/omen/keys.toml";

/// What a key that should do nothing sends. Not 0, which atkbd logs as an
/// unknown key at every press.
pub const KEY_UNKNOWN: u16 = 240;
/// The first of the thirty keycodes the kernel keeps for macro keys. A key
/// with a shortcut or a sequence sends one of these, and omend answers it.
pub const KEY_MACRO1: u16 = 0x290;
pub const MACROS: usize = 30;

/// The longest sequence, and the longest it may take.
const MAX_STEPS: usize = 64;
const MAX_WAIT_MS: u64 = 10_000;

/// One step of a sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Keys pressed together, in this order, and released in reverse.
    Chord(Vec<u16>),
    Wait(Duration),
}

/// What a key is made to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing.
    Off,
    /// Another key. The kernel's own keymap does it, so it works on the
    /// console and at the login screen, and with omend stopped halfway.
    Key(u16),
    /// A shortcut, held for as long as the key is.
    Chord(Vec<u16>),
    /// Steps, played once at each press.
    Sequence(Vec<Step>),
}

impl Action {
    /// `none`, `f13`, `ctrl+shift+esc`, or steps apart by spaces with
    /// waits among them: `ctrl+c 100ms alt+tab 100ms ctrl+v`.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let words: Vec<&str> = text.split_whitespace().collect();
        match words.as_slice() {
            [] => return Err("nothing to do was given".into()),
            [one] if one.eq_ignore_ascii_case("none") => return Ok(Self::Off),
            _ => {}
        }
        if words.len() > MAX_STEPS {
            return Err(format!("{} steps; {MAX_STEPS} is the most", words.len()));
        }
        let mut steps = Vec::with_capacity(words.len());
        let mut waited = 0u64;
        for word in &words {
            let word = word.to_ascii_lowercase();
            if let Some(ms) = word.strip_suffix("ms").and_then(|n| n.parse::<u64>().ok()) {
                waited = waited.saturating_add(ms);
                steps.push(Step::Wait(Duration::from_millis(ms)));
                continue;
            }
            let mut chord = Vec::new();
            for name in word.split('+') {
                let code = key_code(name).ok_or_else(|| format!("'{name}' is not a key name"))?;
                if chord.contains(&code) {
                    return Err(format!("'{word}' has {name} twice"));
                }
                chord.push(code);
            }
            steps.push(Step::Chord(chord));
        }
        if waited > MAX_WAIT_MS {
            return Err(format!(
                "the waits add up to {waited} ms; {MAX_WAIT_MS} is the most"
            ));
        }
        if !steps.iter().any(|s| matches!(s, Step::Chord(_))) {
            return Err("only waits, and no key".into());
        }
        Ok(match steps.as_slice() {
            [Step::Chord(keys)] => match keys.as_slice() {
                [one] => Self::Key(*one),
                _ => Self::Chord(keys.clone()),
            },
            _ => Self::Sequence(steps),
        })
    }

    /// Whether omend has to play it, as opposed to the kernel's keymap.
    pub fn is_macro(&self) -> bool {
        matches!(self, Self::Chord(_) | Self::Sequence(_))
    }
}

/// One key and what it was given to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mapping {
    pub scancode: u32,
    /// What the key sends without this, to put it back.
    pub code: u16,
    /// [`Action::parse`]'s text.
    pub to: String,
}

impl Mapping {
    pub fn action(&self) -> std::result::Result<Action, String> {
        Action::parse(&self.to)
    }
}

/// The file at [`MAP_PATH`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMap {
    #[serde(default, rename = "key")]
    pub keys: Vec<Mapping>,
}

/// Why a key may not be given something else to do. The modifiers, because
/// every shortcut needs them, and Enter, because undoing it needs that.
pub fn cannot_map(code: u16) -> Option<&'static str> {
    if MODIFIERS.contains(&code) {
        Some("a modifier; every shortcut that uses it would stop working")
    } else if code == 28 {
        Some("Enter; the command that undoes this could not be entered")
    } else {
        None
    }
}

impl KeyMap {
    /// A missing file is an empty map.
    pub fn load(path: &std::path::Path) -> std::result::Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let map: Self = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        map.resolve()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(map)
    }

    pub fn save(&self, path: &std::path::Path) -> std::result::Result<(), String> {
        self.resolve()?;
        let body = toml::to_string(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("tmp");
        let text = format!(
            "# Written by 'omenctl keys map'. 'code' is what the key sends without this.\n{body}"
        );
        std::fs::write(&tmp, text)
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Every key with the keycode it is to send and, for a shortcut or a
    /// sequence, what to play when that keycode comes.
    pub fn resolve(&self) -> std::result::Result<Vec<Resolved>, String> {
        let mut out: Vec<Resolved> = Vec::with_capacity(self.keys.len());
        let mut macros = 0;
        for m in &self.keys {
            let name = key_name(m.code);
            if let Some(why) = cannot_map(m.code) {
                return Err(format!("{name} is {why}"));
            }
            if out.iter().any(|r| r.scancode == m.scancode) {
                return Err(format!("{name} (0x{:x}) is there twice", m.scancode));
            }
            let action = m.action().map_err(|e| format!("{name}: {e}"))?;
            let sends = match &action {
                Action::Off => KEY_UNKNOWN,
                Action::Key(code) => *code,
                Action::Chord(_) | Action::Sequence(_) if macros == MACROS => {
                    return Err(format!("{MACROS} shortcuts and sequences is the most"));
                }
                Action::Chord(_) | Action::Sequence(_) => {
                    macros += 1;
                    KEY_MACRO1 + macros as u16 - 1
                }
            };
            out.push(Resolved {
                scancode: m.scancode,
                original: m.code,
                sends,
                action,
            });
        }
        Ok(out)
    }
}

/// A [`Mapping`] ready to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub scancode: u32,
    pub original: u16,
    pub sends: u16,
    pub action: Action,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_is_read_from_what_was_typed() {
        assert_eq!(Action::parse("none"), Ok(Action::Off));
        assert_eq!(Action::parse("F13"), Ok(Action::Key(183)));
        assert_eq!(
            Action::parse("ctrl+shift+esc"),
            Ok(Action::Chord(vec![29, 42, 1]))
        );
        assert_eq!(
            Action::parse("ctrl+c 100ms ctrl+v"),
            Ok(Action::Sequence(vec![
                Step::Chord(vec![29, 46]),
                Step::Wait(Duration::from_millis(100)),
                Step::Chord(vec![29, 47]),
            ]))
        );
        for bad in ["", "50ms", "ctrl+", "nokey", "a+a", "a 9000ms 9000ms b"] {
            assert!(Action::parse(bad).is_err(), "{bad}");
        }
        assert!(Action::parse(&"a ".repeat(65)).is_err());
    }

    #[test]
    fn every_key_has_one_name_and_one_code() {
        for (i, (code, name)) in KEYS.iter().enumerate() {
            assert_eq!(key_code(name), Some(*code));
            assert!(!KEYS[..i].iter().any(|(c, n)| c == code || n == name));
        }
    }

    #[test]
    fn a_map_keeps_what_it_replaced_and_refuses_what_would_lock_someone_out() {
        let map = |scancode, code, to: &str| Mapping {
            scancode,
            code,
            to: to.into(),
        };
        let keys = KeyMap {
            keys: vec![
                map(0x3a, 58, "none"),
                map(0x43, 67, "ctrl+c"),
                map(0x44, 68, "f13"),
                map(0x57, 87, "a b"),
            ],
        };
        let back: KeyMap = toml::from_str(&toml::to_string(&keys).unwrap()).unwrap();
        assert_eq!(back, keys);
        let sends: Vec<u16> = back.resolve().unwrap().iter().map(|r| r.sends).collect();
        assert_eq!(sends, [KEY_UNKNOWN, KEY_MACRO1, 183, KEY_MACRO1 + 1]);

        for bad in [
            vec![map(0x1d, 29, "a")],
            vec![map(0x1c, 28, "a")],
            vec![map(0x3a, 58, "a"), map(0x3a, 58, "b")],
            (0..31).map(|i| map(0x100 + i, 67, "ctrl+c")).collect(),
        ] {
            assert!(KeyMap { keys: bad }.resolve().is_err());
        }
    }

    #[test]
    fn an_event_is_read_where_the_kernel_puts_it() {
        let mut buf = [0u8; EVENT_SIZE];
        buf[16..18].copy_from_slice(&EV_MSC.to_ne_bytes());
        buf[18..20].copy_from_slice(&MSC_SCAN.to_ne_bytes());
        buf[20..24].copy_from_slice(&0xb7i32.to_ne_bytes());
        assert_eq!(parse_event(&buf), (EV_MSC, MSC_SCAN, 0xb7));
    }

    const F1: Expected = Expected {
        label: "F1",
        code: 59,
        name: "f1",
        top_row: true,
    };
    fn press(scancode: u32, code: u16) -> Press {
        Press {
            scancode: Some(scancode),
            code,
        }
    }

    #[test]
    fn a_key_that_sends_a_combination_is_not_broken() {
        // What 8D24's F1 did: Super first, then the key itself.
        let v = judge(&F1, &[press(0xdb, 125), press(0x3b, 59)]);
        assert_eq!(v, Verdict::Right { with: vec![125] });
    }

    #[test]
    fn a_modifier_is_never_offered_as_the_fix() {
        // The rule the first version wrote: Super remapped to F1.
        let v = judge(&F1, &[press(0xdb, 125)]);
        assert_eq!(
            v,
            Verdict::Wrong {
                sent: vec![125],
                fix: None
            }
        );
    }

    #[test]
    fn one_wrong_ordinary_key_is_offered() {
        let v = judge(&F1, &[press(0xab, 138)]);
        assert_eq!(
            v,
            Verdict::Wrong {
                sent: vec![138],
                fix: Some(0xab)
            }
        );
        assert_eq!(judge(&F1, &[]), Verdict::Skipped);
    }

    #[test]
    fn the_rule_is_for_this_board_and_these_keys_only() {
        let rule = hwdb_rule(
            "8D24",
            &[Fix {
                scancode: 0xb7,
                name: "sysrq",
                label: "Print Screen",
            }],
        );
        assert!(rule.contains("evdev:atkbd:dmi:*:svnHP:*:rn8D24:*\n"));
        assert!(rule.contains(" KEYBOARD_KEY_b7=sysrq"));
        assert_eq!(rule.matches("KEYBOARD_KEY_").count(), 1);
    }
}
