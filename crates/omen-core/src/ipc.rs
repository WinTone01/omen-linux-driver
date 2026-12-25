//! The protocol between the daemon and its clients.
//!
//! One JSON object per line over a unix stream socket. Why that: few
//! dependencies, testable by hand with `socat`/`nc`, and the Tauri UI (M3)
//! will speak the same protocol, so there is no second interface to write.
//!
//! Authority model (phase3-plan §4, safety rule 5): the daemon is the only
//! thing that writes to the fan. Clients say what they want done, they do not
//! do it themselves. That keeps clamping, the critical cutout and
//! restore-on-exit guaranteed in a single place, on every path.

use serde::{Deserialize, Serialize};

pub const SOCKET_PATH: &str = "/run/omend/omend.sock";

/// Socket path. `OMEND_SOCKET` overrides it when set.
///
/// Needed to try things without root, to run a second instance on the same
/// machine, and to run in a container. The daemon and the client use the same
/// function, so they always agree on where to look.
pub fn socket_path() -> std::path::PathBuf {
    std::env::var_os("OMEND_SOCKET")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(SOCKET_PATH))
}

/// Unix socket paths must fit in `sockaddr_un.sun_path` - 108 bytes on Linux,
/// terminator included. Past that the kernel's error ("path must be shorter
/// than SUN_LEN") does not say why.
pub const SUN_PATH_MAX: usize = 107;

pub fn check_socket_path(path: &std::path::Path) -> Result<(), String> {
    let len = path.as_os_str().as_encoded_bytes().len();
    if len > SUN_PATH_MAX {
        return Err(format!(
            "socket path too long ({len} bytes, max {SUN_PATH_MAX}): {}\n  \
             pass a shorter one with OMEND_SOCKET",
            path.display()
        ));
    }
    Ok(())
}

/// How the fan should be driven.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum ControlMode {
    /// Default: the curve drives.
    Curve,
    /// Fixed target. The critical cutout still applies - a user request does
    /// not disable thermal protection.
    Manual { rpm: u32 },
    /// Control belongs to the EC.
    Auto,
    /// Fans at full power (WMI 0x27).
    Max,
}

impl std::fmt::Display for ControlMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Curve => f.write_str("curve"),
            Self::Manual { rpm } => write!(f, "manual({rpm} RPM)"),
            Self::Auto => f.write_str("auto"),
            Self::Max => f.write_str("max"),
        }
    }
}

/// One setpoint decision, for the record.
///
/// Kept because the fans misbehaving is a thing you notice afterwards. The
/// journal has the same lines, but a window cannot read the journal, and
/// "what was the machine doing at the time" is exactly the question a log is
/// for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    /// Seconds since the daemon started. Not a wall clock: the daemon may
    /// have started before the clock was set, and what matters here is the
    /// order and the spacing.
    pub uptime_secs: u64,
    /// The sensor that drove it, and its reading.
    pub label: String,
    pub temp_c: f32,
    /// The setpoint that was chosen. 0 means the fans were stopped; `None`
    /// means control was handed to the EC.
    pub target_rpm: Option<u32>,
    /// Why, in words - "curve", "manual", "emergency: ...".
    pub reason: String,
}

/// One tick's readings, for drawing a graph.
///
/// Separate from [`Decision`], which records the moments the setpoint
/// changed. A decision log answers "why is it doing that"; this answers "what
/// has it been doing", and the two questions want different data - a graph
/// with a point only where something changed draws a straight line through
/// the twenty minutes the temperature was climbing.
///
/// Deliberately four small numbers per tick. At two seconds apart, half an
/// hour of history is a few kilobytes, which is the right price for being
/// able to see the last spike after it has passed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// Seconds since the daemon started, like Decision - same reasoning.
    pub uptime_secs: u64,
    /// The sensor driving the curve.
    pub temp_c: f32,
    /// The faster of the two fans, which is the one you hear.
    pub fan_rpm: Option<u32>,
    /// The setpoint in force. `None` means control was with the EC.
    pub target_rpm: Option<u32>,
    /// The palm rest, on a machine whose module reports it. Defaulted so a
    /// window newer than the daemon still reads its samples.
    #[serde(default)]
    pub surface_c: Option<f32>,
}

/// A curve as it travels over the wire: the points plus how to read between
/// them. Same shape as the `[fan]` section of the config file, so an editor
/// round-trips without a translation layer in the middle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveSpec {
    pub points: Vec<crate::curve::Point>,
    #[serde(default)]
    pub interpolation: crate::curve::Interpolation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Current state.
    Status,
    /// Change how the fan is driven.
    SetMode(ControlMode),
    /// Change the platform profile (balanced / performance / low-power).
    SetProfile { profile: String },
    /// Replace the fan curve.
    ///
    /// Validated, written to the config file and then re-read, rather than
    /// swapped into the running governor directly. The file stays the single
    /// source of truth, so what survives a restart is exactly what the editor
    /// showed - there is no "applied but not saved" state to explain.
    SetCurve(CurveSpec),
    /// Give the GPU or the palm rest a curve of its own; no points takes it
    /// away again. Read between points the way the main curve is.
    SetSourceCurve {
        source: crate::curve::Source,
        points: Vec<crate::curve::Point>,
    },
    /// Go back to the built-in curve (OMEN Gaming Hub's table).
    ResetCurve,
    /// Set the keyboard lighting effect. Saved and re-read the same way a
    /// curve is, so it survives a restart.
    SetEffect(crate::anim::EffectSpec),
    /// Replace the list of state triggers.
    SetTriggers {
        triggers: Vec<crate::triggers::Trigger>,
    },
    /// Replace the list of per-application profiles.
    ///
    /// A struct variant rather than a newtype: serde's internally-tagged
    /// representation cannot put a sequence directly under a tag.
    SetAppProfiles { apps: Vec<crate::apps::AppProfile> },
    /// Discrete GPU power policy: whether it may suspend when idle.
    SetDgpuPower(crate::gpu::DgpuPower),
    /// Whether cTGP and Dynamic Boost follow the platform profile.
    SetGpuBoost(crate::gpu::Boost),
    /// How many times the OMEN key has asked for the window. Asked by the
    /// window itself, several times a second, so it is the cheapest request
    /// there is - see omend's hotkey module for why it works this way round.
    OmenKeyPresses,
    /// Which platform profile to select when the daemon starts. `None`
    /// leaves it to whatever the firmware remembers.
    SetStartupProfile { profile: Option<String> },
    /// What the OMEN key does: window / profile / both / none.
    SetOmenKey { action: String },
    /// What to do on mains power and on battery.
    SetPowerRules {
        on_ac: crate::power::PowerRule,
        on_battery: crate::power::PowerRule,
    },
    /// The recent readings, newest last, for a graph.
    Samples { limit: usize },
    /// The recent setpoint decisions, newest last.
    ///
    /// A separate request rather than part of the status: the status is
    /// polled every couple of seconds and this is only looked at when
    /// somebody opens the panel.
    History { limit: usize },
    /// The two lighting switches that are not the effect itself.
    SetLightingOptions {
        restore_on_start: bool,
        off_on_battery: bool,
    },
    /// Frames per second for keyboard effects, 1-60.
    SetLightingFps { fps: u8 },
    /// Run the fans at full power for a while, to clear dust, then go back
    /// to whatever was happening before.
    CleanFans { seconds: u64 },
    /// Which GPU the panel is wired to from the next boot: hybrid, discrete
    /// or uma. Takes effect at the next boot, not now.
    SetGpuMux { mode: String },
    /// Stop charging the battery at this percentage. `None` clears the
    /// limit. Refused on a machine whose kernel exposes no threshold - we do
    /// not pretend to have a control we do not have.
    SetChargeLimit { percent: Option<u8> },
    /// Unleashed, the shared CPU+GPU limit, the battery floors and the EPP
    /// hint, all at once. Checked against HP's ranges, saved, re-read.
    SetPower(crate::limits::PowerConfig),
    /// curve / hub - see config::FanAlgorithm.
    SetFanAlgorithm { algorithm: String },
    /// Feral GameMode started or ended. Sent by `omenctl gamemode on/off`,
    /// which gamemode.ini runs.
    GameMode { on: bool },
    /// What to do while GameMode is active.
    SetGameModeRule { rule: crate::power::PowerRule },
    /// The Hub's automatic switches: performance for a game, and a weak
    /// adapter counted as battery - and the panel's rate in low-power, where
    /// 0 clears it. `None` leaves one as it is.
    SetAutomationSwitches {
        #[serde(default)]
        game_performance: Option<bool>,
        #[serde(default)]
        weak_adapter_is_battery: Option<bool>,
        #[serde(default)]
        eco_refresh_hz: Option<u32>,
    },
    /// Re-read the config from disk.
    Reload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok(Box<Snapshot>),
    /// A struct variant, not a newtype: serde's internally-tagged
    /// representation cannot put a sequence directly under a tag, and the
    /// failure mode is a reply that silently does not serialise.
    History {
        decisions: Vec<Decision>,
    },
    Samples {
        samples: Vec<Sample>,
    },
    Done {
        message: String,
    },
    Error {
        message: String,
    },
    /// The answer to `OmenKeyPresses`: a count that only grows.
    Presses {
        count: u64,
    },
}

/// The daemon's view as of its last tick.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub mode: Option<ControlMode>,
    /// The mode the fan reports in sysfs (auto/manual/max).
    pub hw_mode: Option<String>,
    /// The sensor driving the curve, and its reading.
    pub driver_label: Option<String>,
    pub driver_temp_c: Option<f32>,
    /// The setpoint currently in effect. `None` -> control is with the EC.
    pub target_rpm: Option<u32>,
    pub fan1_rpm: Option<u32>,
    pub fan2_rpm: Option<u32>,
    pub pwm: Option<u8>,
    pub profile: Option<String>,
    /// Whether a safety override is active (the fans are forced to full).
    pub safety_fallback: bool,
    /// Why, in words, so the UI does not have to guess.
    #[serde(default)]
    pub safety_reason: Option<String>,
    pub temps: Vec<(String, f32)>,
    /// What this machine can be asked to do, detected once at startup.
    /// Carried in the status so a window can offer what is there and say why
    /// the rest is absent, without probing sysfs itself.
    #[serde(default)]
    pub caps: Option<crate::caps::Caps>,
    /// The daemon's own version, so a client can notice it is talking to a
    /// build older than the one installed - which after an upgrade means the
    /// service has not been restarted.
    #[serde(default)]
    pub version: Option<String>,
    /// The file the daemon was started with. Clients that edit the
    /// configuration need to edit the same one it is reading, which is not
    /// necessarily the default path.
    #[serde(default)]
    pub config_path: Option<String>,
    /// Seconds left of a dust-clearing run, when one is in progress.
    #[serde(default)]
    pub cleaning_secs_left: Option<u64>,
    /// Set when the hardware is not reporting the setpoint we last wrote.
    #[serde(default)]
    pub drift: Option<String>,
    /// Mains or battery. `None` when it could not be determined.
    #[serde(default)]
    pub on_ac: Option<bool>,
    /// Battery charge, when there is a battery.
    #[serde(default)]
    pub battery_percent: Option<u8>,
    /// The charge limit in force, on a machine that has the control.
    #[serde(default)]
    pub charge_limit: Option<u8>,
    /// Whether the control exists at all, so the UI can offer it or say why
    /// not rather than showing a slider that writes nowhere.
    #[serde(default)]
    pub charge_limit_supported: bool,
    /// The rules for each power source.
    #[serde(default)]
    pub power_ac: crate::power::PowerRule,
    #[serde(default)]
    pub power_battery: crate::power::PowerRule,
    /// The named curve a rule has put in force, when one has. `None` means
    /// the configured curve is running.
    #[serde(default)]
    pub curve_preset: Option<String>,
    /// The profile selected at startup, if one is configured.
    #[serde(default)]
    pub startup_profile: Option<String>,
    /// What the OMEN key is bound to.
    #[serde(default)]
    pub omen_key: Option<String>,
    /// The configured per-application profiles.
    #[serde(default)]
    pub apps: Vec<crate::apps::AppProfile>,
    /// The application profile in force, if one is.
    #[serde(default)]
    pub active_app: Option<String>,
    /// The configured state triggers, and which one is in force.
    #[serde(default)]
    pub triggers: Vec<crate::triggers::Trigger>,
    #[serde(default)]
    pub active_trigger: Option<String>,
    /// How many times the firmware has been caught putting the platform
    /// profile back while the machine was at the top of its thermal range.
    #[serde(default)]
    pub profile_resets: u32,
    /// How long the machine has been idle, by the measure in triggers::Idle.
    /// Reported so a rule built on it can be believed before it fires.
    #[serde(default)]
    pub idle_secs: u64,
    /// Whether the keyboard's colours are remembered and put back at start,
    /// and whether the backlight follows the power source.
    #[serde(default)]
    pub lighting_restore: bool,
    #[serde(default)]
    pub lighting_off_on_battery: bool,
    /// Frames a second for keyboard effects.
    #[serde(default)]
    pub lighting_fps: u8,
    /// The keyboard effect the daemon is drawing, if any.
    #[serde(default)]
    pub effect: Option<crate::anim::EffectSpec>,
    /// The curve currently in effect, so an editor can start from what is
    /// running rather than from the file it hopes is being used.
    #[serde(default)]
    pub curve: Option<CurveSpec>,
    /// The curves the GPU and the palm rest have of their own; empty without.
    #[serde(default)]
    pub gpu_curve: Vec<crate::curve::Point>,
    #[serde(default)]
    pub surface_curve: Vec<crate::curve::Point>,
    /// The graphics mux, on a machine that has one.
    #[serde(default)]
    pub mux: Option<crate::gpu::mux::Mux>,
    /// Discrete GPU runtime power state, when there is a dGPU.
    #[serde(default)]
    pub gpu: Option<crate::gpu::GpuPower>,
    /// cTGP and Dynamic Boost, on a machine whose module reports them.
    #[serde(default)]
    pub gpu_boost: Option<crate::gpu::boost::State>,
    /// Recent things the daemon tried to do to the hardware and could not,
    /// newest last. Bounded, and each carries an id that only grows, so a
    /// client can tell a new failure from one it has already shown.
    #[serde(default)]
    pub problems: Vec<Problem>,
    /// Unleashed, PL1, the shared limit and the palm rest, on a machine
    /// whose module reports them.
    #[serde(default)]
    pub power: Option<PowerState>,
    /// What decides the setpoint: "curve" or "hub".
    #[serde(default)]
    pub fan_algorithm: Option<String>,
    /// With the hub algorithm: which table set is running, and the CPU
    /// average it is reading.
    #[serde(default)]
    pub hub_tables: Option<String>,
    #[serde(default)]
    pub cpu_average_c: Option<f32>,
    /// Whether Feral GameMode has said a game is running, and what that does.
    #[serde(default)]
    pub gamemode: bool,
    #[serde(default)]
    pub gamemode_rule: crate::power::PowerRule,
    /// The Hub's two automatic switches (config::AutomationConfig), and
    /// whether the firmware counts the adapter in use as too weak.
    #[serde(default)]
    pub game_performance: bool,
    #[serde(default)]
    pub weak_adapter_is_battery: bool,
    #[serde(default)]
    pub adapter_weak: bool,
    /// The panel's refresh rate in low-power, when one is configured.
    #[serde(default)]
    pub eco_refresh_hz: Option<u32>,
    /// Whether hp-wmi's automatic mode hands the fans to the EC's curve
    /// (fan::auto_hands_over), so a client can say what "EC default" does.
    #[serde(default)]
    pub auto_hands_over: bool,
    /// The refresh rate the rules in force ask of the panel. Applied by
    /// `omenctl session`, which runs inside the desktop session.
    #[serde(default)]
    pub refresh_hz: Option<u32>,
    pub uptime_secs: u64,
}

/// The power side of the status.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PowerState {
    pub config: crate::limits::PowerConfig,
    /// What those settings may be set to on this board.
    #[serde(default)]
    pub ranges: Option<crate::limits::PowerRanges>,
    /// Whether this machine has Unleashed at all.
    pub unleashed_supported: bool,
    /// PL1 and the shared CPU+GPU limit as the firmware holds them, watts.
    pub pl1_w: Option<u8>,
    pub tpp_w: Option<u8>,
    /// The shared limit the firmware chose itself, read at startup - what
    /// the offsets are added to.
    pub tpp_base_w: Option<u8>,
    /// The palm rest, and whether the GPU is being held back for it (in any
    /// profile, on mains - see omend's powerctl).
    pub surface_c: Option<f32>,
    pub surface_hot: bool,
    /// PL1 is being held under the profile's because the battery drains
    /// with the charger in.
    #[serde(default)]
    pub battery_drain: bool,
    /// The EPP hint in force, and what owns it when it is not us.
    pub epp: Option<String>,
    pub epp_owner: Option<String>,
}

/// Something the daemon was asked or meant to do and the hardware refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub id: u64,
    /// Seconds since the daemon started, when it last happened.
    pub at_secs: u64,
    pub what: String,
}

/// Client side of the protocol. Shared by omenctl and the UI so there is only
/// one implementation of "talk to the daemon".
pub mod client {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    use super::{check_socket_path, socket_path, Request, Response};

    #[derive(Debug, thiserror::Error)]
    pub enum ClientError {
        #[error("{0}")]
        Path(String),
        #[error("could not connect to omend ({path}): {source}")]
        Connect {
            path: String,
            #[source]
            source: std::io::Error,
        },
        #[error("transport error: {0}")]
        Io(#[from] std::io::Error),
        #[error("could not parse the reply: {0}")]
        Json(#[from] serde_json::Error),
        #[error("omend closed the connection without replying")]
        Empty,
    }

    pub fn send(req: &Request) -> Result<Response, ClientError> {
        let path = socket_path();
        check_socket_path(&path).map_err(ClientError::Path)?;
        let stream = UnixStream::connect(&path).map_err(|source| ClientError::Connect {
            path: path.display().to_string(),
            source,
        })?;

        let mut writer = stream.try_clone()?;
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        writer.write_all(line.as_bytes())?;
        writer.flush()?;

        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        if reader.read_line(&mut buf)? == 0 {
            return Err(ClientError::Empty);
        }
        Ok(serde_json::from_str(&buf)?)
    }
}
