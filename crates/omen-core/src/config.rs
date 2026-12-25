//! Configuration. TOML, `/etc/omen/omend.toml`.
//!
//! If the file is absent the built-in defaults are used, so the daemon runs
//! without an install step. If it is present but invalid we do NOT silently
//! fall back to defaults - we error. Where a fan curve is concerned, what
//! matters is what the user wrote, not what we guess they meant.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::anim::{Effect, EffectSpec};
use crate::apps::AppProfile;
use crate::curve::{self, Curve, Interpolation, Point, Source};
use crate::error::{Error, Result};
use crate::fan::{DEFAULT_MAX_RPM, DEFAULT_MIN_RPM};
use crate::gpu::DgpuPower;
use crate::power::PowerRule;
use crate::triggers::Trigger;

pub const DEFAULT_PATH: &str = "/etc/omen/omend.toml";

/// Written at the top of a saved file, because the first question on finding
/// your comments gone is "what did that".
const SAVED_HEADER: &str = "\
# Written by omend. Hand edits are fine - run 'omenctl reload' afterwards -
# but saving a curve from omenctl or the GUI rewrites this file and drops any
# comments you add.

";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub fan: FanConfig,
    #[serde(default)]
    pub safety: SafetyConfig,
    #[serde(default)]
    pub lighting: LightingConfig,

    /// Per-application profiles, in priority order: the first entry whose
    /// process is running wins.
    #[serde(default, rename = "app")]
    pub apps: Vec<AppProfile>,

    /// Rules that follow the machine's own state - temperature, idleness,
    /// the lid, the charge left. Same priority rule as the applications: the
    /// first one whose condition holds wins, and an application profile
    /// beats all of them.
    #[serde(default, rename = "trigger")]
    pub triggers: Vec<Trigger>,

    #[serde(default)]
    pub automation: AutomationConfig,

    #[serde(default)]
    pub graphics: GraphicsConfig,

    #[serde(default)]
    pub battery: BatteryConfig,

    /// Unleashed, the shared CPU+GPU limit, the battery floors and the EPP
    /// hint. See limits.rs.
    #[serde(default)]
    pub power: crate::limits::PowerConfig,
}

/// The battery charge limit, on a machine whose kernel offers one.
///
/// Kept here rather than left to whatever wrote it last because the threshold
/// does not always survive a suspend or a driver reload, and a limit that
/// quietly stops applying is worse than one that was never set - the whole
/// point is that it holds for months without being looked at.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatteryConfig {
    /// Stop charging at this percentage. `None` - the default - means the
    /// machine's own setting is left alone, including a limit set in BIOS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_limit: Option<u8>,
}

/// Discrete GPU power: whether it may sleep (gpu::DgpuPower), and whether its
/// power allowance follows the profile (gpu::Boost). The mux is not here -
/// the firmware keeps that setting itself.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphicsConfig {
    #[serde(default)]
    pub dgpu_power: DgpuPower,
    /// cTGP and Dynamic Boost with the profile, or left alone.
    #[serde(default)]
    pub gpu_boost: crate::gpu::Boost,
}

/// Settings for the things omend does on its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationConfig {
    /// Platform profile to select when the daemon starts.
    ///
    /// The firmware remembers the last profile across a reboot, which is
    /// usually what you want and occasionally not: a machine that was left on
    /// performance for one evening stays there. Naming one here makes the
    /// starting point explicit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_profile: Option<String>,

    /// What to do on mains power, and on battery.
    ///
    /// Empty rules mean "leave it alone", which is the default: a laptop that
    /// changes its own performance profile when you unplug it is a surprise
    /// unless you asked for it.
    #[serde(default)]
    pub on_ac: PowerRule,
    #[serde(default)]
    pub on_battery: PowerRule,

    /// What to do while Feral GameMode is active - `omenctl gamemode on` and
    /// `off`, called from gamemode.ini's start and end scripts. Applied and
    /// put back the way an application profile is, and outranked by one: a
    /// profile naming the game is the more specific statement.
    #[serde(default, skip_serializing_if = "PowerRule::is_empty")]
    pub gamemode: PowerRule,

    /// While GameMode says a game is running and `gamemode` above names
    /// nothing, select performance - on mains, with an adapter the firmware
    /// counts as enough, and not over performance or Unleashed. OMEN Gaming
    /// Hub's `AutoSwitchToPerformanceMode`, which is on by default there
    /// too. Needs gamemode.ini to call omenctl (`omenctl gamemode setup`).
    #[serde(default = "yes")]
    pub game_performance: bool,

    /// Take an adapter the firmware counts as too weak for battery: the
    /// `on_battery` rule applies while it is the one plugged in. The Hub's
    /// `AutoSwitchToEcoMode`, off by default there too.
    #[serde(default)]
    pub weak_adapter_is_battery: bool,

    /// The internal panel's refresh rate while the profile is low-power, in
    /// Hz. The Hub's Eco mode always drops the panel to 60 and puts it back
    /// on the way out; here it is asked for. Applied by `omenctl session`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eco_refresh_hz: Option<u32>,

    /// What the OMEN key does.
    ///
    /// On Windows it opens the Gaming Hub, which is what someone pressing it
    /// expects, so that is the default here too. Cycling the performance
    /// profile is the other useful thing to bind it to - it needs no window
    /// and no desktop - so both are offered.
    #[serde(default)]
    pub omen_key: OmenKey,

    /// How often the process list is checked, in seconds.
    ///
    /// Every check walks /proc. Five seconds is quick enough that a game is
    /// on its loading screen when the profile lands, and slow enough that the
    /// walk is nothing.
    #[serde(default = "default_app_scan")]
    pub app_scan_secs: u64,
}

/// What pressing the OMEN key should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OmenKey {
    /// Open the window, or raise it if it is already running. What the key
    /// does on Windows.
    #[default]
    Window,
    /// Step through the performance profiles.
    Profile,
    /// Both: raise the window and step the profile.
    Both,
    /// Nothing.
    None,
}

impl OmenKey {
    pub fn opens_window(self) -> bool {
        matches!(self, Self::Window | Self::Both)
    }

    pub fn cycles_profile(self) -> bool {
        matches!(self, Self::Profile | Self::Both)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Profile => "profile",
            Self::Both => "both",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "window" | "app" | "gui" => Some(Self::Window),
            "profile" => Some(Self::Profile),
            "both" => Some(Self::Both),
            "none" | "off" => Some(Self::None),
            _ => None,
        }
    }
}

impl std::fmt::Display for OmenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self {
            startup_profile: None,
            omen_key: OmenKey::default(),
            on_ac: PowerRule::default(),
            on_battery: PowerRule::default(),
            gamemode: PowerRule::default(),
            game_performance: true,
            weak_adapter_is_battery: false,
            eco_refresh_hz: None,
            app_scan_secs: default_app_scan(),
        }
    }
}

fn default_app_scan() -> u64 {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanConfig {
    /// Disables running the curve entirely; the daemon only observes.
    #[serde(default = "yes")]
    pub enabled: bool,

    /// What decides the setpoint: `curve`, the one below, or `hub`, OMEN
    /// Gaming Hub's own per-mode tables (hubfan.rs).
    #[serde(default)]
    pub algorithm: FanAlgorithm,

    /// Sampling interval, in seconds.
    #[serde(default = "default_interval")]
    pub interval_secs: u64,

    /// How far the temperature must fall before the setpoint is lowered.
    #[serde(default = "default_down_delta")]
    pub hysteresis_c: f32,

    /// Minimum time between two setpoint changes, in seconds.
    #[serde(default = "default_dwell")]
    pub min_dwell_secs: u64,

    #[serde(default = "default_min_rpm")]
    pub min_rpm: u32,

    #[serde(default = "default_max_rpm")]
    pub max_rpm: u32,

    /// Setpoints are rounded to this step. 100 by default, because the EC's
    /// fan target is in hundreds of RPM (Phase 1 §3.2) - writing finer just
    /// produces WMI calls that land on the same EC value.
    #[serde(default = "default_step_rpm")]
    pub step_rpm: u32,

    /// How values between two curve points are worked out.
    ///
    /// `step` by default, because OMEN Gaming Hub's curve is a lookup table
    /// at 5 C granularity rather than a continuous curve (Phase 1 §6.3).
    /// `linear` ramps between the points instead.
    #[serde(default)]
    pub interpolation: Interpolation,

    /// `rpm = 0` -> fans off at that temperature, with the setpoint still
    /// ours. NOT the same as handing control to the EC; see fan::set_idle.
    #[serde(default)]
    pub curve: Vec<Point>,

    /// A curve of the GPU's own. With one, `curve` follows the CPU alone and
    /// the fans run at whichever asks for most; empty, `curve` follows the
    /// hotter of the two.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_curve: Vec<Point>,

    /// The same for the palm rest, in its own temperatures. Empty: the palm
    /// rest does not drive the fans.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surface_curve: Vec<Point>,
}

/// What decides the fan setpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FanAlgorithm {
    /// The configured curve, through the governor. What this project has
    /// always run.
    #[default]
    Curve,
    /// OMEN Gaming Hub's CPU, GPU and surface tables for the profile in
    /// force. The curve is kept but not run.
    Hub,
}

impl FanAlgorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Curve => "curve",
            Self::Hub => "hub",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "curve" => Some(Self::Curve),
            "hub" | "omen" | "ogh" => Some(Self::Hub),
            _ => None,
        }
    }
}

impl std::fmt::Display for FanAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyConfig {
    /// Above this temperature the curve is abandoned and control returns to
    /// the EC. If a software bug is holding the fans low, let the hardware
    /// take its own curve back.
    #[serde(default = "default_critical")]
    pub critical_c: f32,

    /// How far the temperature must fall to leave the safety fallback.
    #[serde(default = "default_recover")]
    pub recover_delta_c: f32,

    /// Above this temperature, fans reading 0 RPM means cooling has failed.
    ///
    /// Measured on this machine (2026-09-11): with `pwm1_enable = 2` the fans
    /// stayed at 0 RPM while the CPU climbed 78 -> 85 C in twelve seconds
    /// under load. The EC does NOT take the curve back the way upstream's
    /// `HP_FAN_SPEED_AUTOMATIC` comment implies, at least once the driver has
    /// been in manual mode. So "hand control to the EC" cannot be treated as
    /// a safe resting state, and something has to notice when it is not
    /// working.
    ///
    /// Kept well above any legitimate fan-stop (the EC idles the fans in the
    /// 40s) and well below the critical cutout.
    #[serde(default = "default_stall_temp")]
    pub stall_temp_c: f32,

    /// How long the fans may read 0 RPM above `stall_temp_c` before we force
    /// them to full power. A few seconds of grace covers a fan spinning up
    /// and the tachometer lagging.
    #[serde(default = "default_stall_grace")]
    pub stall_grace_secs: u64,
}

fn yes() -> bool {
    true
}
fn default_interval() -> u64 {
    2
}
fn default_down_delta() -> f32 {
    5.0
}
fn default_dwell() -> u64 {
    20
}
fn default_min_rpm() -> u32 {
    DEFAULT_MIN_RPM
}
fn default_max_rpm() -> u32 {
    DEFAULT_MAX_RPM
}
fn default_step_rpm() -> u32 {
    crate::curve::EC_STEP_RPM
}
fn default_critical() -> f32 {
    // Strix Point's Tjmax is around 100 C. The cutout must sit ABOVE the top
    // of the curve (90 C as shipped), otherwise the curve's most aggressive region can
    // never be used - the cutout fires first. See validate().
    97.0
}
fn default_recover() -> f32 {
    10.0
}
fn default_stall_temp() -> f32 {
    75.0
}
fn default_stall_grace() -> u64 {
    6
}

/// Keyboard lighting.
///
/// Colours are NOT kept here: they live in the LED class, where the kernel
/// already remembers them and where anything else on the system can set them
/// too (see leds.rs). Only the animation belongs to us, because an animation
/// is a thing that has to keep running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightingConfig {
    /// none / breathing / wave / spectrum.
    #[serde(default)]
    pub effect: Effect,

    /// 1 (slowest) to 10 (fastest).
    #[serde(default = "default_speed")]
    pub speed: u8,

    /// Base colour for the effects that take one, as `[r, g, b]`.
    #[serde(default = "default_effect_color")]
    pub color: [u8; 3],

    /// Second colour, for the effects that take two (the right-hand end of
    /// a gradient).
    #[serde(default = "default_effect_color2")]
    pub color2: [u8; 3],

    /// Put the zone colours back when the daemon starts.
    ///
    /// The LED class does not survive a reboot or a module reload - the
    /// keyboard comes up in whatever the firmware left - so the only way to
    /// have the colours you chose is for something to write them again. The
    /// daemon remembers them below and does it.
    #[serde(default)]
    pub restore_on_start: bool,

    /// The colours to restore, remembered automatically while no effect is
    /// running. Not something to edit by hand; the keyboard is the editor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<[u8; 3]>,

    /// The keyboard's brightness, 1-100, remembered and restored with the
    /// colours.
    ///
    /// Needed because the firmware cannot give it back: it stores the
    /// already-dimmed colour bytes and an on/off switch, so after a reboot or
    /// a module reload the driver starts at full. Never 0 - a keyboard that
    /// was dark when this was last checked is not one to switch off at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<u8>,

    /// The keyboard was switched off - by hand, with Fn+F4 or a brightness
    /// of 0 - when this was last checked, and should come up off.
    ///
    /// Separate from `brightness` so switching it back on returns to the
    /// level it had. Not set when it was the battery rule that switched it
    /// off: that is the machine's doing, not a choice to remember.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub backlight_off: bool,

    /// Turn the keyboard backlight off when the machine is on battery.
    ///
    /// Worth a real amount on this laptop: the backlight is the only thing
    /// here that draws power continuously for decoration.
    #[serde(default)]
    pub off_on_battery: bool,

    /// Frames per second while an effect runs.
    ///
    /// Ten was the first default, on the idea that four zones do not need
    /// more. It is visibly steppy: at speed 5 a spectrum moves 1.5 % of the
    /// colour wheel per frame, ten times a second. A frame is cheap - the
    /// driver folds its four zones into one WMI call, and the colours are
    /// memory-mapped EC RAM, not port I/O - so thirty is the default, and
    /// sixty is allowed.
    #[serde(default = "default_fps")]
    pub fps: u8,
}

impl Default for LightingConfig {
    fn default() -> Self {
        let spec = EffectSpec::default();
        Self {
            effect: spec.effect,
            speed: spec.speed,
            color: default_effect_color(),
            color2: default_effect_color2(),
            restore_on_start: false,
            zones: Vec::new(),
            brightness: None,
            backlight_off: false,
            off_on_battery: false,
            fps: default_fps(),
        }
    }
}

impl LightingConfig {
    pub fn spec(&self) -> EffectSpec {
        EffectSpec {
            effect: self.effect,
            speed: self.speed,
            color: crate::leds::Rgb {
                r: self.color[0],
                g: self.color[1],
                b: self.color[2],
            },
            color2: crate::leds::Rgb {
                r: self.color2[0],
                g: self.color2[1],
                b: self.color2[2],
            },
        }
    }

    pub fn set_spec(&mut self, spec: EffectSpec) {
        self.effect = spec.effect;
        self.speed = spec.speed;
        self.color = [spec.color.r, spec.color.g, spec.color.b];
        self.color2 = [spec.color2.r, spec.color2.g, spec.color2.b];
    }

    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs_f32(1.0 / self.fps.clamp(1, 60) as f32)
    }
}

fn default_fps() -> u8 {
    30
}

fn default_speed() -> u8 {
    EffectSpec::default().speed
}

fn default_effect_color() -> [u8; 3] {
    let c = EffectSpec::default().color;
    [c.r, c.g, c.b]
}

fn default_effect_color2() -> [u8; 3] {
    let c = EffectSpec::default().color2;
    [c.r, c.g, c.b]
}

impl Default for FanConfig {
    fn default() -> Self {
        Self {
            enabled: yes(),
            algorithm: FanAlgorithm::default(),
            interval_secs: default_interval(),
            hysteresis_c: default_down_delta(),
            min_dwell_secs: default_dwell(),
            min_rpm: default_min_rpm(),
            max_rpm: default_max_rpm(),
            step_rpm: default_step_rpm(),
            interpolation: Interpolation::default(),
            curve: Vec::new(),
            gpu_curve: Vec::new(),
            surface_curve: Vec::new(),
        }
    }
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            critical_c: default_critical(),
            recover_delta_c: default_recover(),
            stall_temp_c: default_stall_temp(),
            stall_grace_secs: default_stall_grace(),
        }
    }
}

impl Config {
    /// Defaults when the file is absent; parsed when present; an ERROR when
    /// it is present and broken.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = crate::sysfs::read_string(path)?;
        let mut cfg: Self =
            toml::from_str(&raw).map_err(|e| Error::Curve(format!("{path:?}: {e}")))?;
        cfg.power.fit(crate::limits::board());
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn default_path() -> PathBuf {
        PathBuf::from(DEFAULT_PATH)
    }

    pub fn validate(&self) -> Result<()> {
        if self.fan.interval_secs == 0 {
            return Err(Error::Curve("interval_secs cannot be 0".into()));
        }
        if self.fan.step_rpm == 0 {
            return Err(Error::Curve("step_rpm cannot be 0".into()));
        }
        if self.fan.min_rpm >= self.fan.max_rpm {
            return Err(Error::Curve(format!(
                "min_rpm ({}) >= max_rpm ({})",
                self.fan.min_rpm, self.fan.max_rpm
            )));
        }
        for app in &self.apps {
            if app.process.trim().is_empty() {
                return Err(Error::Curve(
                    "an application profile has an empty process name".into(),
                ));
            }
            crate::display::check_rate(app.refresh_hz)
                .map_err(|e| Error::Curve(format!("{}: refresh_hz: {e}", app.process)))?;
            if !app.zones.is_empty() && app.zone_colours().is_none() {
                return Err(Error::Curve(format!(
                    "{}: zones takes one colour or {}, got {}",
                    app.process,
                    crate::leds::ZONE_COUNT,
                    app.zones.len()
                )));
            }
        }
        for trigger in &self.triggers {
            trigger.check().map_err(Error::Curve)?;
        }
        for (what, rule) in [
            ("on_ac", &self.automation.on_ac),
            ("on_battery", &self.automation.on_battery),
            ("gamemode", &self.automation.gamemode),
        ] {
            if let Some(p) = &rule.profile {
                if p.trim().is_empty() {
                    return Err(Error::Curve(format!("{what}.profile is empty")));
                }
            }
            crate::display::check_rate(rule.refresh_hz)
                .map_err(|e| Error::Curve(format!("{what}.refresh_hz: {e}")))?;
        }
        crate::display::check_rate(self.automation.eco_refresh_hz)
            .map_err(|e| Error::Curve(format!("eco_refresh_hz: {e}")))?;
        if let Some(limit) = self.battery.charge_limit {
            if !(crate::battery::MIN_LIMIT..=100).contains(&limit) {
                return Err(Error::Curve(format!(
                    "battery.charge_limit must be between {} and 100, got {limit}",
                    crate::battery::MIN_LIMIT
                )));
            }
        }
        self.power
            .check(crate::limits::board())
            .map_err(|e| Error::Curve(format!("[power] {e}")))?;
        if self.automation.app_scan_secs == 0 {
            return Err(Error::Curve("app_scan_secs cannot be 0".into()));
        }
        if self.lighting.fps == 0 || self.lighting.fps > 60 {
            return Err(Error::Curve(format!(
                "lighting fps must be between 1 and 60, got {}",
                self.lighting.fps
            )));
        }
        if self.safety.recover_delta_c <= 0.0 {
            return Err(Error::Curve("recover_delta_c must be positive".into()));
        }
        if self.safety.stall_temp_c >= self.safety.critical_c {
            return Err(Error::Curve(format!(
                "stall_temp_c ({:.0} C) must be below critical_c ({:.0} C)",
                self.safety.stall_temp_c, self.safety.critical_c
            )));
        }

        // Curve validity is checked in Curve::new.
        let curve = self.curve()?;

        // If the cutout fires before the top of the curve is reached, the
        // curve's most aggressive region becomes dead code: control moves to
        // the EC before the temperature ever gets there. Say so rather than
        // accepting it silently.
        let top = curve.points().last().map(|p| p.temp_c).unwrap_or_default();
        if self.safety.critical_c <= top {
            return Err(Error::Curve(format!(
                "critical_c ({:.0} C) must be above the top of the curve ({top:.0} C), \
                 otherwise the top of the curve is never used",
                self.safety.critical_c
            )));
        }
        for source in [Source::Gpu, Source::Surface] {
            let Some(curve) = self
                .source_curve(source)
                .map_err(|e| Error::Curve(format!("{}_curve: {e}", source.as_str())))?
            else {
                continue;
            };
            let top = curve.points().last().map(|p| p.temp_c).unwrap_or_default();
            if self.safety.critical_c <= top {
                return Err(Error::Curve(format!(
                    "critical_c ({:.0} C) must be above the top of {}_curve ({top:.0} C)",
                    self.safety.critical_c,
                    source.as_str()
                )));
            }
        }
        Ok(())
    }

    /// The curve a source has of its own, when it has one.
    pub fn source_curve(&self, source: Source) -> Result<Option<Curve>> {
        let points = self.source_points(source);
        if points.is_empty() {
            return Ok(None);
        }
        Curve::with_interpolation(points.clone(), self.fan.interpolation).map(Some)
    }

    pub fn source_points(&self, source: Source) -> &Vec<Point> {
        match source {
            Source::Gpu => &self.fan.gpu_curve,
            Source::Surface => &self.fan.surface_curve,
        }
    }

    /// The configured curve, or the built-in default when none is given.
    pub fn curve(&self) -> Result<Curve> {
        if self.fan.curve.is_empty() {
            Ok(curve::default_curve())
        } else {
            Curve::with_interpolation(self.fan.curve.clone(), self.fan.interpolation)
        }
    }

    /// Writes the configuration back out.
    ///
    /// Via a temporary file in the same directory and a rename, so a crash or
    /// a full disk halfway through leaves the previous configuration intact
    /// rather than a truncated one the daemon would refuse to start with.
    ///
    /// Comments in the file are lost - this serialises the parsed struct, it
    /// does not edit the text. That is the price of letting a GUI own the
    /// curve, and the reason the shipped file says so at the top.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;

        let body = toml::to_string_pretty(self)
            .map_err(|e| Error::Curve(format!("could not serialise the configuration: {e}")))?;
        let text = format!("{SAVED_HEADER}{body}");

        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(|source| Error::Write {
            path: dir.to_owned(),
            source,
        })?;

        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text.as_bytes()).map_err(|source| Error::Write {
            path: tmp.clone(),
            source,
        })?;
        std::fs::rename(&tmp, path).map_err(|source| Error::Write {
            path: path.to_owned(),
            source,
        })?;
        Ok(())
    }

    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.fan.interval_secs)
    }

    pub fn min_dwell(&self) -> Duration {
        Duration::from_secs(self.fan.min_dwell_secs)
    }

    pub fn app_scan_interval(&self) -> Duration {
        Duration::from_secs(self.automation.app_scan_secs)
    }

    pub fn stall_grace(&self) -> Duration {
        Duration::from_secs(self.safety.stall_grace_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_falls_back_to_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.fan.enabled);
        assert_eq!(cfg.safety.critical_c, 97.0);
        cfg.validate().unwrap();
        assert_eq!(cfg.curve().unwrap().points().len(), 10);
    }

    #[test]
    fn the_shipped_file_parses_and_validates() {
        // Every new setting gets documented there, commented or not; a typo
        // in it would stop the daemon on a fresh install.
        let cfg: Config = toml::from_str(include_str!("../../../packaging/omend.toml")).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.fan.algorithm, FanAlgorithm::Curve);
        assert_eq!(cfg.power, crate::limits::PowerConfig::default());
        let auto = AutomationConfig::default();
        assert_eq!(cfg.automation.game_performance, auto.game_performance);
        assert_eq!(
            cfg.automation.weak_adapter_is_battery,
            auto.weak_adapter_is_battery
        );
    }

    #[test]
    fn hps_ranges_are_enforced_in_the_file_too() {
        let cfg: Config = toml::from_str("[power]\nunleashed_surface_c = 60\n").unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("unleashed_surface_c"), "{err}");
    }

    #[test]
    fn a_refresh_rate_that_is_not_one_is_refused() {
        let cfg: Config = toml::from_str("[automation.on_battery]\nrefresh_hz = 5\n").unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        // A silently swallowed typo means the user thinks their setting is in
        // effect when it is not - dangerous for a fan curve.
        let r: std::result::Result<Config, _> = toml::from_str("[fan]\nenabld = true\n");
        assert!(r.is_err());
    }

    #[test]
    fn a_source_curve_survives_a_round_trip_and_is_checked() {
        let mut cfg = Config::default();
        assert!(cfg.source_curve(Source::Gpu).unwrap().is_none());
        cfg.fan.gpu_curve = Source::Gpu.hub_curve().points().to_vec();
        cfg.fan.surface_curve = Source::Surface.hub_curve().points().to_vec();
        cfg.automation.eco_refresh_hz = Some(60);
        let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        back.validate().unwrap();
        let gpu = back.source_curve(Source::Gpu).unwrap().unwrap();
        assert_eq!(gpu.target(80.0), Some(3300));

        cfg.fan.gpu_curve[9].temp_c = 99.0;
        assert!(cfg.validate().is_err(), "above the critical cutout");
        cfg.fan.gpu_curve[9] = cfg.fan.gpu_curve[8];
        assert!(cfg.validate().is_err(), "two points at one temperature");
    }

    #[test]
    fn an_application_takes_one_colour_or_four() {
        let with = |zones: &str| -> Config {
            toml::from_str(&format!("[[app]]\nprocess = \"cs2\"\nzones = {zones}\n")).unwrap()
        };
        assert!(with("[[255, 0, 0]]").validate().is_ok());
        assert!(with("[[1,2,3],[1,2,3],[1,2,3],[1,2,3]]").validate().is_ok());
        assert!(with("[[1,2,3],[1,2,3]]").validate().is_err());
    }

    #[test]
    fn a_broken_curve_fails_the_config() {
        let cfg: Config = toml::from_str(
            r#"
            [fan]
            curve = [
              { temp_c = 60.0, rpm = 3000 },
              { temp_c = 70.0, rpm = 2000 },
            ]
            "#,
        )
        .unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn the_cutout_must_be_above_the_curve() {
        // The curve runs to 95 C but the cutout is at 90 C, so the top of the
        // curve can never be used. That is a contradiction, not a preference.
        let cfg: Config = toml::from_str("[safety]\ncritical_c = 90.0\n").unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("critical_c"), "{err}");
    }

    #[test]
    fn a_custom_curve_is_read() {
        let cfg: Config = toml::from_str(
            r#"
            [fan]
            interval_secs = 5
            curve = [
              { temp_c = 50.0, rpm = 0 },
              { temp_c = 80.0, rpm = 4000 },
            ]

            [safety]
            critical_c = 95.0
            "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.interval(), Duration::from_secs(5));
        assert_eq!(cfg.curve().unwrap().target(80.0), Some(4000));
    }
}
