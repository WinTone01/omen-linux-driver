//! Unleashed, PL1 and the shared CPU+GPU limit.
//!
//! What OMEN Gaming Hub does beyond the three thermal profiles, on the board
//! it was read from. The protocol and every number below are in
//! docs/research/hub-gap.md: the WMI commands came out of the Hub's logs and
//! the DSDT, the limits out of the platform configurations the Hub ships for
//! this chassis: `Khalilah_STX_N22X4X6` for board 8D24 (Strix Point) and
//! `Khalilah_DRG_N22X4X6` for 8E35 (Dragon Range). What differs between the
//! two is in [`Board`], what they share in [`platform`].
//!
//! omen-kbd-rgb 0.3.0 does the firmware calls and exposes plain watts; this
//! is the policy on top - the ranges HP allows, the defaults it uses, and the
//! loop that holds the palm rest under a temperature in Unleashed.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const DIR: &str = "/sys/devices/platform/omen-kbd-rgb";

/// The profile name Unleashed is offered under, next to the firmware's own.
pub const UNLEASHED: &str = "unleashed";

/// The palm-rest thresholds and the PL1 floor of one mode, from the eight-entry
/// arrays of the platform configuration (`IrOverheatThreshold`,
/// `IrPl1Threshold`, `IrReleaseThreshold`, `NbPL1LowerBound`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    pub overheat_c: u8,
    pub pl1_c: u8,
    pub release_c: u8,
    pub floor_w: u8,
}

/// HP's numbers that depend on the board. Ranges are what the Hub lets a user
/// pick; the rest is what it sets by itself.
#[derive(Debug, Clone, Copy)]
pub struct Board {
    /// PL1 in Unleashed: the Hub's slider. It starts at the top.
    pub pl1_min_w: u8,
    pub pl1_max_w: u8,
    /// The surface temperature Unleashed holds the palm rest under.
    pub surface_min_c: u8,
    pub surface_max_c: u8,
    /// The most the shared CPU+GPU limit goes to (`TppMaxValue`).
    pub tpp_max_w: u8,
    /// The lowest PL1 a draining battery takes a profile to
    /// (`BatteryLowerBound`; 35 is the Hub's own default).
    pub drain_floor_w: u8,
    /// Balanced and Eco: index 2 of the arrays. Its floor is Unleashed's too
    /// (`AdaptivePowerControlV1.SetNbPL1LowerBound`).
    pub balanced: Thresholds,
    /// Performance: index 7.
    pub performance: Thresholds,
    /// The fan tables.
    pub fans: crate::hubfan::BoardTables,
}

pub const BOARD_8D24: Board = Board {
    pl1_min_w: 25,
    pl1_max_w: 71,
    surface_min_c: 44,
    surface_max_c: 54,
    tpp_max_w: 65,
    drain_floor_w: 35,
    balanced: Thresholds {
        overheat_c: 52,
        pl1_c: 49,
        release_c: 43,
        floor_w: 30,
    },
    performance: Thresholds {
        overheat_c: 54,
        pl1_c: 50,
        release_c: 44,
        floor_w: 35,
    },
    fans: crate::hubfan::TABLES_8D24,
};

/// Read out of the Hub on an 8D24 machine; not measured on an 8E35 yet.
pub const BOARD_8E35: Board = Board {
    pl1_min_w: 45,
    pl1_max_w: 80,
    surface_min_c: 42,
    surface_max_c: 54,
    tpp_max_w: 72,
    drain_floor_w: 45,
    balanced: Thresholds {
        overheat_c: 55,
        pl1_c: 52,
        release_c: 45,
        floor_w: 45,
    },
    performance: Thresholds {
        overheat_c: 55,
        pl1_c: 54,
        release_c: 47,
        floor_w: 45,
    },
    fans: crate::hubfan::TABLES_8E35,
};

impl Board {
    /// The numbers for a DMI board name. Anything that is not 8E35 gets
    /// 8D24's, the board the rest was measured on.
    pub fn named(name: &str) -> &'static Self {
        match name {
            "8E35" => &BOARD_8E35,
            _ => &BOARD_8D24,
        }
    }

    /// How far above the design value the shared limit can be raised.
    pub fn tpp_max_offset_w(&self) -> u8 {
        self.tpp_max_w - platform::TPP_DESIGN_W
    }

    /// What the shared limit is raised to for an offset: the design value
    /// plus the offset, no further than HP's maximum.
    pub fn tpp_raised(&self, base: u8, offset: u8) -> u8 {
        base.saturating_add(offset.min(self.tpp_max_offset_w()))
            .min(self.tpp_max_w)
    }

    /// The ranges as a client needs them.
    pub fn ranges(&self) -> PowerRanges {
        PowerRanges {
            pl1_w: (self.pl1_min_w, self.pl1_max_w),
            surface_c: (self.surface_min_c, self.surface_max_c),
            tpp_offset_max_w: self.tpp_max_offset_w(),
        }
    }
}

/// The numbers for the board this runs on, looked up once.
pub fn board() -> &'static Board {
    static BOARD: std::sync::OnceLock<&'static Board> = std::sync::OnceLock::new();
    BOARD.get_or_init(|| {
        let name = std::fs::read_to_string("/sys/class/dmi/id/board_name").unwrap_or_default();
        Board::named(name.trim())
    })
}

/// What the settings may be set to on this board, for the window and omenctl.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerRanges {
    pub pl1_w: (u8, u8),
    pub surface_c: (u8, u8),
    pub tpp_offset_max_w: u8,
}

/// HP's numbers that are the same on both boards.
pub mod platform {
    /// How far below the limit the surface must fall before PL1 is given
    /// back - the Hub's `UnleashedModeIrReleaseThresholdOffset`.
    pub const SURFACE_RELEASE_C: u8 = 5;
    /// PL1 taken away per cycle at the limit, and how often the loop runs.
    pub const SURFACE_PL1_STEP_W: u8 = 5;
    pub const SURFACE_CYCLE_SECS: u64 = 30;
    /// The battery charge below which the Hub will not stay in a mode.
    pub const PERFORMANCE_MIN_BATTERY: u8 = 10;
    pub const UNLEASHED_MIN_BATTERY: u8 = 40;

    /// The PL1 the firmware's own profiles use. Put back on every change to
    /// one of them, so a raised limit does not outlive the mode that raised
    /// it: the firmware does not reset PL1 with the profile (measured
    /// 2026-10-09 - after Unleashed, balanced and performance both drew 71 W).
    ///
    /// Low-power is 55 like balanced because it is the same firmware profile:
    /// hp-wmi writes HPCM 0x30 for both, and the low-power cap comes from
    /// amd-pmf, not from PL1. The numbers are HP's (`PL1DefaultValue`,
    /// `NbPL1UpperBoundPerformance`) and the ones `omenctl profile measure`
    /// found before anything here wrote PL1 (profile-power.md).
    pub fn profile_pl1(profile: &str) -> Option<u8> {
        match profile {
            "low-power" | "balanced" | "quiet" | "cool" => Some(55),
            "performance" => Some(60),
            _ => None,
        }
    }

    /// The shared CPU+GPU limit the Hub works from (its
    /// `DefaultConcurrentTdp`, logged as `SetConcurrentTdp - value=45`). Not
    /// the limit in force, which follows the profile - 30 W was read on Linux
    /// while the Hub saw 45 - but the design value: byte 8 of the firmware's
    /// design data, which [`super::tpp_default`] reads. Both boards' DSDTs
    /// say 45; this is for when it cannot be read. (8E35's platform file has
    /// a `TppMinValue` of 55, which the Hub lowers to a smaller design value.)
    pub const TPP_DESIGN_W: u8 = 45;

    /// The GPU slowdown temperature the Hub sends with every profile
    /// (`GpsMaxTemperature`), and the one it drops to while the palm rest is
    /// too hot in balanced (`GpsMinTemperature`).
    pub const GPU_SLOWDOWN_C: u8 = 87;
    pub const GPU_SLOWDOWN_HOT_C: u8 = 75;

    /// Below this charge, on mains, a battery that is still discharging takes
    /// PL1 down (`BatteryLifeThreshold` and the 3 % `BatteryDrainBuffer`
    /// above it, in which PL1 is held).
    pub const DRAIN_THRESHOLD: u8 = 90;
    pub const DRAIN_BUFFER: u8 = 3;
    /// Watts a second PL1 loses while the battery drains: one per pass of the
    /// Hub's loop, which is two seconds ([`crate::hubfan::PASS_SECS`]).
    pub const DRAIN_STEP_DOWN_W: f32 = 0.5;

    /// How often PL1 is given back a step outside Unleashed, and written again
    /// even when it has not changed: every fifteenth pass (`RecorderLong`).
    pub const PL1_RAISE_SECS: f32 = 30.0;

    /// That step (`Increase`): 5 W, 10 on a CPU under 85 °C and 1 on one over
    /// 90 (`CpuTemperatureThresholdLower`, `CpuTemperatureThreshold`). The Hub
    /// averages three readings for it; one is close enough for a step taken
    /// twice a minute.
    pub fn pl1_raise_w(cpu_c: Option<f32>) -> u8 {
        match cpu_c {
            Some(c) if c > 90.0 => 1,
            Some(c) if c < 85.0 => 10,
            _ => 5,
        }
    }
}

/// How the GPU is held back while the palm rest is over its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceGpu {
    /// Dynamic Boost off; cTGP stays. Performance and Unleashed
    /// (`PpabOffWhenIrOverheat`).
    BoostOff,
    /// cTGP and Dynamic Boost off, and the GPU's slowdown temperature down to
    /// [`platform::GPU_SLOWDOWN_HOT_C`]. Balanced and low-power.
    Throttle,
}

/// The palm-rest limits OMEN Gaming Hub applies in a profile, on mains.
///
/// From the platform configuration for the board ([`Board`]); Unleashed uses
/// its own surface setting for all three, released five degrees below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceLimits {
    /// At or above: PL1 loses a step each cycle, and the GPU is held back.
    pub overheat_c: u8,
    /// At or above, while rising: PL1 loses a step per degree risen (at most
    /// three). Equal to `overheat_c` in Unleashed.
    pub pl1_c: u8,
    /// At or below: the limit lets go, and PL1 and the GPU come back.
    pub release_c: u8,
    /// The lowest PL1 the loop goes to.
    pub floor_w: u8,
    /// The PL1 the profile runs at, which the loop never exceeds.
    pub max_w: u8,
    pub gpu: SurfaceGpu,
    /// PL1 comes back all at once when a limit lets go - Unleashed, whose
    /// branch of the Hub's loop writes the configured value on its next pass.
    /// Elsewhere it climbs a step every [`platform::PL1_RAISE_SECS`].
    pub at_once: bool,
}

impl SurfaceLimits {
    /// The Hub's limits for `profile` on `board`, with Unleashed's from
    /// `cfg`. `None` for a profile it does not watch the palm rest in.
    pub fn for_profile(board: &Board, profile: &str, cfg: &PowerConfig) -> Option<Self> {
        use platform::*;
        let firmware = |t: Thresholds, gpu| {
            Some(Self {
                overheat_c: t.overheat_c,
                pl1_c: t.pl1_c,
                release_c: t.release_c,
                floor_w: t.floor_w,
                max_w: profile_pl1(profile)?,
                gpu,
                at_once: false,
            })
        };
        match profile {
            "low-power" | "balanced" | "quiet" | "cool" => {
                firmware(board.balanced, SurfaceGpu::Throttle)
            }
            "performance" => firmware(board.performance, SurfaceGpu::BoostOff),
            UNLEASHED => Some(Self {
                overheat_c: cfg.unleashed_surface_c,
                pl1_c: cfg.unleashed_surface_c,
                release_c: cfg.unleashed_surface_c.saturating_sub(SURFACE_RELEASE_C),
                floor_w: board.balanced.floor_w.min(cfg.unleashed_pl1_w),
                max_w: cfg.unleashed_pl1_w,
                gpu: SurfaceGpu::BoostOff,
                at_once: true,
            }),
            _ => None,
        }
    }

    /// The charge below which a draining battery takes PL1 down: what the
    /// Hub derives from the minimum-battery settings in performance and
    /// Unleashed (100 minus them), and its platform default elsewhere.
    pub fn drain_threshold(profile: &str, cfg: &PowerConfig) -> u8 {
        match profile {
            UNLEASHED => 100u8.saturating_sub(cfg.min_battery_unleashed),
            "performance" => 100u8.saturating_sub(cfg.min_battery_performance),
            _ => platform::DRAIN_THRESHOLD,
        }
    }
}

fn path(file: &str) -> PathBuf {
    Path::new(DIR).join(file)
}

fn read_u8(file: &str) -> Option<u8> {
    std::fs::read_to_string(path(file))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn write(file: &str, value: impl std::fmt::Display) -> Result<()> {
    let p = path(file);
    std::fs::write(&p, value.to_string()).map_err(|source| Error::Write { path: p, source })
}

/// Whether this machine has Unleashed (omen-kbd-rgb 0.3.0 on 8D24 and 8E35).
pub fn has_unleashed() -> bool {
    path("unleashed").exists()
}

/// Whether HPCM reads Unleashed. `None` when there is no such mode here.
pub fn unleashed() -> Option<bool> {
    read_u8("unleashed").map(|v| v == 1)
}

pub fn set_unleashed(on: bool) -> Result<()> {
    write("unleashed", u8::from(on))
}

/// Where the hp-wmi this project builds says whether Fn+P goes on from
/// performance to Unleashed (fix-auto.sh). Stock hp-wmi has no such file, and
/// its Fn+P goes round the kernel's own profiles.
const FN_P: &str = "/sys/devices/platform/hp-wmi/fn_p_unleashed";

/// Lets Fn+P reach Unleashed, or not. On only while omend runs: the limit
/// that holds the palm rest in Unleashed is omend's, not the firmware's.
/// Written only when it is not so already; nothing where there is no file.
pub fn set_fn_p_unleashed(on: bool) -> std::io::Result<()> {
    let want = if on { "1" } else { "0" };
    match std::fs::read_to_string(FN_P) {
        Ok(now) if now.trim() == want => Ok(()),
        Ok(_) => std::fs::write(FN_P, want),
        Err(_) => Ok(()),
    }
}

/// PL1 as the EC holds it, in watts.
pub fn pl1() -> Option<u8> {
    read_u8("cpu_pl1")
}

pub fn set_pl1(watts: u8) -> Result<()> {
    write("cpu_pl1", watts)
}

/// The shared CPU+GPU limit in force, in watts.
pub fn tpp() -> Option<u8> {
    read_u8("gpu_tpp").filter(|w| *w > 0)
}

/// The shared limit the platform is designed for - byte 8 of the firmware's
/// design data, the Hub's `DefaultConcurrentTdp`, which it adds the
/// performance and Unleashed offsets to (omen-kbd-rgb 0.4.0). `None` without
/// it; [`platform::TPP_DESIGN_W`] stands in then.
pub fn tpp_default() -> Option<u8> {
    read_u8("gpu_tpp_default").filter(|w| *w > 0)
}

pub fn set_tpp(watts: u8) -> Result<()> {
    write("gpu_tpp", watts)
}

/// What the configuration asks of Unleashed and of the performance profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerConfig {
    /// PL1 in Unleashed, watts. 25-71 on 8D24, 45-80 on 8E35; the Hub starts
    /// at the top, and so does this when nothing is configured.
    #[serde(default = "default_pl1")]
    pub unleashed_pl1_w: u8,
    /// The surface temperature Unleashed keeps under, °C. 44-54 on 8D24,
    /// 42-54 on 8E35.
    #[serde(default = "default_surface")]
    pub unleashed_surface_c: u8,
    /// Watts added to the shared CPU+GPU limit in Unleashed. 0-20 on 8D24,
    /// 0-27 on 8E35.
    #[serde(default = "default_unleashed_tpp")]
    pub unleashed_tpp_offset_w: u8,
    /// The same, in the performance profile. The Hub's default is none.
    #[serde(default)]
    pub performance_tpp_offset_w: u8,
    /// On battery, below this charge the performance profile gives way to
    /// balanced. 0 turns the floor off.
    #[serde(default = "default_min_performance")]
    pub min_battery_performance: u8,
    /// On battery, below this charge Unleashed gives way to performance.
    #[serde(default = "default_min_unleashed")]
    pub min_battery_unleashed: u8,
    /// The CPU's energy-performance preference follows the profile, when
    /// nothing else (power-profiles-daemon, tuned) is already doing it.
    #[serde(default = "yes")]
    pub epp_follows_profile: bool,
}

fn default_pl1() -> u8 {
    board().pl1_max_w
}
fn default_surface() -> u8 {
    board().surface_max_c
}
fn default_unleashed_tpp() -> u8 {
    board().tpp_max_offset_w()
}
fn default_min_performance() -> u8 {
    platform::PERFORMANCE_MIN_BATTERY
}
fn default_min_unleashed() -> u8 {
    platform::UNLEASHED_MIN_BATTERY
}
fn yes() -> bool {
    true
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            unleashed_pl1_w: default_pl1(),
            unleashed_surface_c: default_surface(),
            unleashed_tpp_offset_w: default_unleashed_tpp(),
            performance_tpp_offset_w: 0,
            min_battery_performance: default_min_performance(),
            min_battery_unleashed: default_min_unleashed(),
            epp_follows_profile: true,
        }
    }
}

impl PowerConfig {
    /// Raises a PL1 under the board's lowest to it. For a file read from
    /// disk: 8E35 was given 8D24's range before it had its own, and a value
    /// that was accepted then must not keep the daemon from starting now.
    pub fn fit(&mut self, board: &Board) {
        if (BOARD_8D24.pl1_min_w..board.pl1_min_w).contains(&self.unleashed_pl1_w) {
            self.unleashed_pl1_w = board.pl1_min_w;
        }
    }

    /// HP's ranges for `board`. Not ours to widen: past them is a machine
    /// nobody has measured.
    pub fn check(&self, board: &Board) -> std::result::Result<(), String> {
        let within = |what: &str, v: u8, lo: u8, hi: u8| {
            if (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(format!("{what} must be between {lo} and {hi}, got {v}"))
            }
        };
        within(
            "unleashed_pl1_w",
            self.unleashed_pl1_w,
            board.pl1_min_w,
            board.pl1_max_w,
        )?;
        within(
            "unleashed_surface_c",
            self.unleashed_surface_c,
            board.surface_min_c,
            board.surface_max_c,
        )?;
        within(
            "unleashed_tpp_offset_w",
            self.unleashed_tpp_offset_w,
            0,
            board.tpp_max_offset_w(),
        )?;
        within(
            "performance_tpp_offset_w",
            self.performance_tpp_offset_w,
            0,
            board.tpp_max_offset_w(),
        )?;
        within(
            "min_battery_performance",
            self.min_battery_performance,
            0,
            100,
        )?;
        within("min_battery_unleashed", self.min_battery_unleashed, 0, 100)?;
        Ok(())
    }

    /// The lowest charge `profile` may run at on battery; 0 for none.
    pub fn battery_floor(&self, profile: &str) -> u8 {
        match profile {
            UNLEASHED => self.min_battery_unleashed,
            "performance" => self.min_battery_performance,
            _ => 0,
        }
    }
}

/// The profile to fall back to when the battery is below `profile`'s floor,
/// stepping down until one fits. `None` when `profile` may stay.
pub fn battery_fallback(cfg: &PowerConfig, profile: &str, percent: u8) -> Option<&'static str> {
    if percent >= cfg.battery_floor(profile) {
        return None;
    }
    if profile == UNLEASHED && percent >= cfg.battery_floor("performance") {
        return Some("performance");
    }
    Some("balanced")
}

/// The palm-rest limit: the Hub's loop (`CheckIfHandledByIrSensorV1`), one
/// cycle at a time.
///
/// Every [`platform::SURFACE_CYCLE_SECS`] the palm rest is read against the
/// profile's [`SurfaceLimits`]:
///
/// * at or above the PL1 threshold the surface is *handled*, until it falls
///   back to the release point;
/// * at or above the overheat threshold PL1 loses
///   [`platform::SURFACE_PL1_STEP_W`] and the GPU is held back;
/// * below that, still rising past the PL1 threshold, PL1 loses a step per
///   degree risen, three at most;
/// * below that, no longer rising, above the release point, PL1 creeps back,
///   more the faster it falls;
/// * at the release point the limit lets go, and the profile's PL1 comes back:
///   at once in Unleashed, a step a cycle elsewhere
///   ([`platform::pl1_raise_w`]). The Hub climbs only while the CPU is using
///   what it has; under less load the limit is not what holds it.
#[derive(Debug, Clone)]
pub struct SurfaceGuard {
    limits: SurfaceLimits,
    pl1: u8,
    last_c: Option<u8>,
    handled: bool,
    hot: bool,
}

/// What one cycle decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceStep {
    /// The PL1 to hold now.
    pub pl1: u8,
    /// Whether the GPU is held back: from the first overheat until release.
    pub hot: bool,
}

impl SurfaceGuard {
    pub fn new(limits: SurfaceLimits) -> Self {
        Self {
            limits,
            pl1: limits.max_w,
            last_c: None,
            handled: false,
            hot: false,
        }
    }

    pub fn limits(&self) -> &SurfaceLimits {
        &self.limits
    }

    pub fn pl1(&self) -> u8 {
        self.pl1
    }

    pub fn is_hot(&self) -> bool {
        self.hot
    }

    /// `raise_w` is what PL1 gets back in a cycle once the limit has let go.
    pub fn cycle(&mut self, surface_c: u8, raise_w: u8) -> SurfaceStep {
        use platform::*;
        let l = self.limits;
        let gap = self.last_c.map_or(0, |last| surface_c as i16 - last as i16);
        self.last_c = Some(surface_c);

        if surface_c >= l.pl1_c {
            self.handled = true;
        }
        let mut pl1 = self.pl1 as i16;
        if surface_c >= l.overheat_c {
            self.hot = true;
            pl1 -= SURFACE_PL1_STEP_W as i16;
        } else if gap > 0 && surface_c >= l.pl1_c {
            pl1 -= gap.min(3) * SURFACE_PL1_STEP_W as i16;
        } else if gap <= 0 && surface_c > l.release_c {
            pl1 += 1 - gap * 2;
        }
        if self.handled && surface_c <= l.release_c {
            self.handled = false;
            self.hot = false;
        }
        if !self.handled {
            pl1 = if l.at_once {
                l.max_w as i16
            } else {
                pl1 + raise_w as i16
            };
        }
        self.pl1 = pl1.clamp(l.floor_w as i16, l.max_w as i16) as u8;
        SurfaceStep {
            pl1: self.pl1,
            hot: self.hot,
        }
    }
}

/// PL1 while the battery drains on mains: the Hub's `ProcessBatteryDrain`.
///
/// An adapter that cannot keep up shows as a battery discharging with the
/// charger in. Below the threshold the Hub takes PL1 down a watt every two
/// seconds, to [`Board::drain_floor_w`]; in the few percent above it, PL1 is
/// held; once the battery stops draining, PL1 climbs back to the profile's, a
/// step every [`platform::PL1_RAISE_SECS`]. In Unleashed nothing is held and
/// it comes back at once.
#[derive(Debug, Clone)]
pub struct DrainGuard {
    cap: f32,
    max_w: u8,
    floor_w: u8,
    at_once: bool,
    /// Seconds since the last step back up.
    waited: f32,
}

impl DrainGuard {
    pub fn new(board: &Board, limits: &SurfaceLimits) -> Self {
        Self {
            cap: limits.max_w as f32,
            max_w: limits.max_w,
            floor_w: board.drain_floor_w.max(limits.floor_w).min(limits.max_w),
            at_once: limits.at_once,
            waited: 0.0,
        }
    }

    /// The most PL1 may be now.
    pub fn cap(&self) -> u8 {
        self.cap.round() as u8
    }

    /// Whether PL1 is being held under the profile's for the battery.
    pub fn limiting(&self) -> bool {
        self.cap() < self.max_w
    }

    /// `draining` is a battery discharging while on mains; `secs` the time
    /// since the last call; `raise_w` a step back up.
    pub fn step(
        &mut self,
        draining: bool,
        percent: u8,
        threshold: u8,
        secs: f32,
        raise_w: u8,
    ) -> u8 {
        use platform::*;
        let secs = secs.clamp(0.0, 30.0);
        if draining && percent < threshold {
            self.cap -= DRAIN_STEP_DOWN_W * secs;
            self.waited = 0.0;
        } else if self.at_once {
            self.cap = self.max_w as f32;
        } else if draining && percent < threshold.saturating_add(DRAIN_BUFFER) {
            // Held where it is.
            self.waited = 0.0;
        } else {
            self.waited += secs;
            if self.waited >= PL1_RAISE_SECS {
                self.waited = 0.0;
                self.cap += raise_w as f32;
            }
        }
        self.cap = self.cap.clamp(self.floor_w as f32, self.max_w as f32);
        self.cap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_hps_and_pass_hps_ranges() {
        let cfg = PowerConfig::default();
        assert_eq!(cfg.unleashed_pl1_w, board().pl1_max_w);
        assert_eq!(cfg.unleashed_surface_c, 54);
        cfg.check(board()).unwrap();
    }

    #[test]
    fn every_firmware_profile_gets_its_pl1_back() {
        // Measured: after Unleashed, low-power then balanced then performance
        // all held its 71 W, because only the direct exit restored anything
        // and low-power had no value to restore.
        for p in ["low-power", "balanced", "performance"] {
            let w = platform::profile_pl1(p).unwrap_or_else(|| panic!("{p} has no PL1"));
            assert!(w < BOARD_8D24.pl1_max_w, "{p}");
        }
        assert_eq!(platform::profile_pl1(UNLEASHED), None);
    }

    #[test]
    fn a_pl1_beyond_hps_range_is_refused() {
        let cfg = PowerConfig {
            unleashed_pl1_w: 80,
            ..cfg_8d24()
        };
        assert!(cfg
            .check(&BOARD_8D24)
            .unwrap_err()
            .contains("unleashed_pl1_w"));
        cfg.check(&BOARD_8E35).unwrap();
        let cfg = PowerConfig {
            unleashed_pl1_w: 81,
            ..cfg_8d24()
        };
        assert!(cfg.check(&BOARD_8E35).is_err());
    }

    #[test]
    fn a_file_from_before_8e35_had_its_own_range_still_loads() {
        let mut cfg = PowerConfig {
            unleashed_pl1_w: 30,
            ..cfg_8d24()
        };
        cfg.fit(&BOARD_8D24);
        assert_eq!(cfg.unleashed_pl1_w, 30, "8D24's own range is left alone");
        assert!(cfg.check(&BOARD_8E35).is_err());
        cfg.fit(&BOARD_8E35);
        assert_eq!(cfg.unleashed_pl1_w, 45);
        cfg.check(&BOARD_8E35).unwrap();
        // What was never accepted is not repaired.
        cfg.unleashed_pl1_w = 10;
        cfg.fit(&BOARD_8E35);
        assert!(cfg.check(&BOARD_8E35).is_err());
    }

    #[test]
    fn each_board_has_its_own_numbers() {
        assert_eq!(Board::named("8D24").pl1_max_w, 71);
        assert_eq!(Board::named("8E35").pl1_max_w, 80);
        assert_eq!(Board::named("").pl1_max_w, 71, "8D24's where unknown");
        assert_eq!(BOARD_8D24.tpp_max_offset_w(), 20);
        assert_eq!(BOARD_8E35.tpp_max_offset_w(), 27);

        let l = |p| SurfaceLimits::for_profile(&BOARD_8E35, p, &cfg_8d24()).unwrap();
        let b = l("balanced");
        assert_eq!((b.overheat_c, b.pl1_c, b.release_c), (55, 52, 45));
        assert_eq!((b.floor_w, b.max_w), (45, 55));
        let p = l("performance");
        assert_eq!((p.overheat_c, p.pl1_c, p.release_c), (55, 54, 47));
        assert_eq!((p.floor_w, p.max_w), (45, 60));
        assert_eq!(l(UNLEASHED).floor_w, 45);
    }

    #[test]
    fn the_battery_floor_steps_down_one_mode_at_a_time() {
        let cfg = PowerConfig::default();
        assert_eq!(battery_fallback(&cfg, UNLEASHED, 80), None);
        assert_eq!(battery_fallback(&cfg, UNLEASHED, 30), Some("performance"));
        assert_eq!(battery_fallback(&cfg, UNLEASHED, 5), Some("balanced"));
        assert_eq!(battery_fallback(&cfg, "performance", 9), Some("balanced"));
        assert_eq!(battery_fallback(&cfg, "balanced", 1), None);
    }

    #[test]
    fn a_floor_of_zero_is_off() {
        let cfg = PowerConfig {
            min_battery_unleashed: 0,
            min_battery_performance: 0,
            ..PowerConfig::default()
        };
        assert_eq!(battery_fallback(&cfg, UNLEASHED, 1), None);
    }

    #[test]
    fn at_the_limit_pl1_comes_down_and_boost_goes_off() {
        let mut g = SurfaceGuard::new(unleashed(54, 71));
        assert_eq!(g.cycle(50, 5).pl1, 71);
        let step = g.cycle(54, 5);
        assert_eq!(step.pl1, 66);
        assert!(step.hot);
        assert_eq!(g.cycle(56, 5).pl1, 61);
    }

    #[test]
    fn pl1_never_leaves_hps_range() {
        let mut g = SurfaceGuard::new(unleashed(44, 71));
        for _ in 0..30 {
            g.cycle(60, 5);
        }
        assert_eq!(g.pl1(), BOARD_8D24.balanced.floor_w);
        g.cycle(30, 5);
        assert_eq!(
            g.pl1(),
            71,
            "given back at once, but not past the configured value"
        );
    }

    #[test]
    fn a_configured_pl1_under_the_floor_is_the_floor() {
        let mut g = SurfaceGuard::new(unleashed(44, 25));
        for _ in 0..5 {
            g.cycle(60, 5);
        }
        assert_eq!(g.pl1(), 25);
    }

    #[test]
    fn rising_but_under_the_limit_holds() {
        let mut g = SurfaceGuard::new(unleashed(54, 71));
        g.cycle(55, 5);
        g.cycle(55, 5);
        let held = g.pl1();
        // 49 is the release point: cool enough for a step back.
        g.cycle(49, 5);
        assert!(g.pl1() > held);
        // Then warming again, still under the limit: nothing more is given
        // back while it climbs.
        let before = g.pl1();
        g.cycle(51, 5);
        assert_eq!(g.pl1(), before, "rising: hold");
    }

    #[test]
    fn cool_again_ends_the_hot_state() {
        let mut g = SurfaceGuard::new(unleashed(54, 71));
        assert!(g.cycle(54, 5).hot);
        assert!(
            g.cycle(52, 5).hot,
            "warm but under the limit: still held off"
        );
        assert!(!g.cycle(45, 5).hot);
    }

    /// 8D24's settings, whatever machine the tests run on.
    fn cfg_8d24() -> PowerConfig {
        PowerConfig {
            unleashed_pl1_w: 71,
            unleashed_surface_c: 54,
            unleashed_tpp_offset_w: 20,
            ..PowerConfig::default()
        }
    }

    fn unleashed(surface_c: u8, pl1_w: u8) -> SurfaceLimits {
        let cfg = PowerConfig {
            unleashed_surface_c: surface_c,
            unleashed_pl1_w: pl1_w,
            ..cfg_8d24()
        };
        SurfaceLimits::for_profile(&BOARD_8D24, UNLEASHED, &cfg).unwrap()
    }

    fn limits(profile: &str) -> SurfaceLimits {
        SurfaceLimits::for_profile(&BOARD_8D24, profile, &cfg_8d24()).unwrap()
    }

    #[test]
    fn every_profile_has_the_hubs_limits() {
        let b = limits("balanced");
        assert_eq!((b.overheat_c, b.pl1_c, b.release_c), (52, 49, 43));
        assert_eq!((b.floor_w, b.max_w, b.gpu), (30, 55, SurfaceGpu::Throttle));
        assert_eq!(limits("low-power"), b, "Eco is the balanced entry");
        let p = limits("performance");
        assert_eq!((p.overheat_c, p.pl1_c, p.release_c), (54, 50, 44));
        assert_eq!((p.floor_w, p.max_w, p.gpu), (35, 60, SurfaceGpu::BoostOff));
        let u = limits(UNLEASHED);
        assert_eq!((u.overheat_c, u.pl1_c, u.release_c), (54, 54, 49));
        assert_eq!((u.floor_w, u.max_w), (30, 71));
        for l in [b, p, u] {
            assert!(l.release_c < l.pl1_c && l.pl1_c <= l.overheat_c, "{l:?}");
            assert_eq!(platform::profile_pl1("performance"), Some(p.max_w));
        }
        assert_eq!(
            SurfaceLimits::for_profile(&BOARD_8D24, "custom", &cfg_8d24()),
            None
        );
    }

    #[test]
    fn a_cool_palm_rest_leaves_the_profile_alone() {
        let mut g = SurfaceGuard::new(limits("balanced"));
        for c in [35, 40, 45, 48, 44] {
            let step = g.cycle(c, 5);
            assert_eq!((step.pl1, step.hot), (55, false), "{c} C");
        }
    }

    #[test]
    fn a_rising_palm_rest_costs_a_step_per_degree() {
        let mut g = SurfaceGuard::new(limits("performance"));
        g.cycle(48, 5);
        // 50 is the PL1 threshold: two degrees risen, two steps.
        assert_eq!(g.cycle(50, 5).pl1, 50);
        // Four more: three steps at most.
        assert_eq!(g.cycle(54 - 1, 5).pl1, 35, "three steps, and the floor");
        assert!(!g.is_hot(), "under the overheat threshold the GPU is left");
    }

    #[test]
    fn balanced_overheat_throttles_the_gpu_until_release() {
        let mut g = SurfaceGuard::new(limits("balanced"));
        assert!(g.cycle(52, 5).hot);
        assert_eq!(g.pl1(), 50);
        // Falling, still above the release point: PL1 creeps back, held off.
        let step = g.cycle(47, 5);
        assert!(step.hot);
        assert_eq!(step.pl1, 55, "50 + 1 + 2 x 5, at the profile's bound");
        let step = g.cycle(46, 5);
        assert!(step.hot);
        // 43 releases it.
        assert_eq!(
            g.cycle(43, 5),
            SurfaceStep {
                pl1: 55,
                hot: false
            }
        );
    }

    #[test]
    fn a_draining_battery_takes_pl1_down_a_watt_every_two_seconds() {
        let mut d = DrainGuard::new(&BOARD_8D24, &limits("performance"));
        assert_eq!(d.step(true, 95, 90, 2.0, 5), 60, "above the threshold");
        assert_eq!(d.step(true, 92, 90, 2.0, 5), 60, "in the buffer: held");
        assert_eq!(d.step(true, 89, 90, 2.0, 5), 59);
        assert!(d.limiting());
        for _ in 0..30 {
            d.step(true, 80, 90, 2.0, 5);
        }
        assert_eq!(d.cap(), 35);
        // In the buffer after a drain: held, not given back.
        assert_eq!(d.step(true, 91, 90, 30.0, 5), 35);
        // Charging again: back a step every thirty seconds.
        for _ in 0..14 {
            assert_eq!(d.step(false, 80, 90, 2.0, 5), 35);
        }
        assert_eq!(d.step(false, 80, 90, 2.0, 5), 40);
        for _ in 0..4 {
            d.step(false, 80, 90, 30.0, 5);
        }
        assert!(!d.limiting());
    }

    #[test]
    fn unleashed_gets_its_pl1_back_from_a_drain_at_once() {
        let mut d = DrainGuard::new(&BOARD_8D24, &limits(UNLEASHED));
        assert_eq!(d.step(true, 50, 60, 20.0, 5), 61);
        assert_eq!(d.step(true, 61, 60, 2.0, 5), 71, "no buffer either");
    }

    #[test]
    fn a_drain_stops_at_the_boards_floor() {
        let l = SurfaceLimits::for_profile(&BOARD_8E35, "balanced", &cfg_8d24()).unwrap();
        let mut d = DrainGuard::new(&BOARD_8E35, &l);
        for _ in 0..30 {
            d.step(true, 80, 90, 2.0, 5);
        }
        assert_eq!(d.cap(), 45);
    }

    #[test]
    fn a_firmware_profile_climbs_back_a_step_a_cycle() {
        let mut g = SurfaceGuard::new(limits("performance"));
        for _ in 0..6 {
            g.cycle(56, 5);
        }
        assert_eq!(g.pl1(), 35);
        assert_eq!(g.cycle(44, 5).pl1, 40, "released, not at once");
        assert_eq!(g.cycle(44, 10).pl1, 50, "a cool CPU gets it back faster");
        assert_eq!(platform::pl1_raise_w(Some(70.0)), 10);
        assert_eq!(platform::pl1_raise_w(Some(87.0)), 5);
        assert_eq!(platform::pl1_raise_w(Some(95.0)), 1);
        assert_eq!(platform::pl1_raise_w(None), 5);
    }

    #[test]
    fn the_shared_limit_is_raised_from_the_design_value() {
        let b = &BOARD_8D24;
        assert_eq!(b.tpp_raised(45, 20), 65, "8D24: 45 + 20, HP's maximum");
        assert_eq!(b.tpp_raised(45, 0), 45);
        assert_eq!(b.tpp_raised(45, 50), 65, "the offset is capped");
        assert_eq!(b.tpp_raised(50, 20), 65, "and so is the result");
        assert_eq!(BOARD_8E35.tpp_raised(45, 27), 72);
    }

    #[test]
    fn the_drain_threshold_follows_the_battery_floors() {
        let cfg = PowerConfig::default();
        assert_eq!(SurfaceLimits::drain_threshold(UNLEASHED, &cfg), 60);
        assert_eq!(SurfaceLimits::drain_threshold("performance", &cfg), 90);
        assert_eq!(SurfaceLimits::drain_threshold("balanced", &cfg), 90);
    }
}
