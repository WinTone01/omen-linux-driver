//! Fan curve, plus a governor that prevents hunting.
//!
//! Three design decisions live here:
//!
//! 1. **`rpm = 0` means "fans off, setpoint still ours".** The machine is
//!    silent at idle from the factory - the EC stops the fans completely at
//!    45 C - and forcing 1800 RPM down there would make it LOUDER than
//!    stock. But "off" must not be spelled by handing control to the EC:
//!    once this driver has been in manual mode the EC does not take its own
//!    curve back, and the fans then stay stopped while the machine heats up.
//!    So the bottom of the curve is manual mode at pwm 0, which the next
//!    sample can undo.
//!
//! 2. **Setpoints are rounded to the hardware's resolution.** Phase 1 §3.2:
//!    the EC's fan target (`SRP1`/`SRP2`) is in hundreds of RPM, so the real
//!    step is 100 RPM. `pwm1` being 0-255 makes it look finer, but the kernel
//!    reduces it with `pwm_to_rpm`: pwm 99 and 100 both land on EC value 18.
//!    Without rounding we would issue WMI calls that change nothing for every
//!    0.1 C of drift.
//!
//! 3. **Going up is free, coming down is delayed.** More cooling is always the
//!    safe direction and applies immediately. Reducing it requires both a
//!    temperature drop of at least the hysteresis and a minimum dwell time -
//!    otherwise the fan oscillates around a threshold.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A single point on the curve. `rpm = 0` -> fans off (still our setpoint).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub temp_c: f32,
    pub rpm: u32,
}

/// The desired fan state. `None` = fans off.
pub type Target = Option<u32>;

/// How a value between two points is worked out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interpolation {
    /// Hold each point's value until the next one is reached.
    ///
    /// The default, because this is what OMEN Gaming Hub does: the curve it
    /// ships in `profiles.json` is a lookup table at 5 C granularity, not a
    /// continuous curve (Phase 1 §6.3). At 75 C its table says 2400 RPM;
    /// interpolating between the 70 C and 80 C entries would say 2100 and be
    /// quieter than stock.
    #[default]
    Step,
    /// Straight line between the two neighbouring points.
    Linear,
}

/// The EC's fan target is in hundreds of RPM (Phase 1 §3.2), so this is the
/// real step size.
pub const EC_STEP_RPM: u32 = 100;

/// Ordering by "how much cooling", for comparisons. The idle region sits at
/// the bottom of the curve, so it ranks lowest.
fn cooling_rank(t: Target) -> u32 {
    t.unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct Curve {
    points: Vec<Point>,
    interpolation: Interpolation,
}

impl Curve {
    pub fn new(points: Vec<Point>) -> Result<Self> {
        Self::with_interpolation(points, Interpolation::default())
    }

    pub fn with_interpolation(
        mut points: Vec<Point>,
        interpolation: Interpolation,
    ) -> Result<Self> {
        if points.len() < 2 {
            return Err(Error::Curve("at least two points are required".into()));
        }
        points.sort_by(|a, b| a.temp_c.total_cmp(&b.temp_c));

        for w in points.windows(2) {
            if w[0].temp_c == w[1].temp_c {
                return Err(Error::Curve(format!(
                    "two points at the same temperature: {} C",
                    w[0].temp_c
                )));
            }
            // The fan cannot slow down as the temperature rises.
            if w[1].rpm != 0 && w[0].rpm > w[1].rpm {
                return Err(Error::Curve(format!(
                    "RPM decreases between {} C and {} C ({} -> {})",
                    w[0].temp_c, w[1].temp_c, w[0].rpm, w[1].rpm
                )));
            }
            // The idle region may only sit at the bottom of the curve; a 0
            // in the middle would mean the fans stop again as the machine
            // gets hotter, which is not a curve anyone means to draw.
            if w[0].rpm != 0 && w[1].rpm == 0 {
                return Err(Error::Curve(format!(
                    "fans off (rpm=0) is only allowed at the bottom of the curve, found one at {} C",
                    w[1].temp_c
                )));
            }
        }
        Ok(Self {
            points,
            interpolation,
        })
    }

    pub fn points(&self) -> &[Point] {
        &self.points
    }

    pub fn interpolation(&self) -> Interpolation {
        self.interpolation
    }

    /// The target for a given temperature.
    ///
    /// Below the first point the first point applies; above the last, the
    /// last one does. In between it depends on [`Interpolation`].
    pub fn target(&self, temp_c: f32) -> Target {
        let first = self.points[0];
        let last = self.points[self.points.len() - 1];

        if temp_c <= first.temp_c {
            return (first.rpm != 0).then_some(first.rpm);
        }
        if temp_c >= last.temp_c {
            return (last.rpm != 0).then_some(last.rpm);
        }

        if self.interpolation == Interpolation::Step {
            // The last point at or below this temperature. Searching from the
            // end matters: at a point's exact temperature that point wins, not
            // the one below it, so 70.0 C reads 2400 and not 1800.
            let p = self
                .points
                .iter()
                .rev()
                .find(|p| temp_c >= p.temp_c)
                .unwrap_or(&first);
            return (p.rpm != 0).then_some(p.rpm);
        }

        for w in self.points.windows(2) {
            let (a, b) = (w[0], w[1]);
            if temp_c >= a.temp_c && temp_c <= b.temp_c {
                // Interpolating out of the idle region into the first real
                // point is meaningless - off is a state, not an RPM value.
                if a.rpm == 0 {
                    return (b.rpm != 0).then_some(b.rpm);
                }
                let ratio = (temp_c - a.temp_c) / (b.temp_c - a.temp_c);
                let rpm = a.rpm as f32 + ratio * (b.rpm as f32 - a.rpm as f32);
                return Some(rpm.round() as u32);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct Applied {
    temp_c: f32,
    target: Target,
    at: Instant,
}

/// Runs the curve with hysteresis.
#[derive(Debug)]
pub struct Governor {
    curve: Curve,
    down_delta_c: f32,
    min_dwell: Duration,
    step_rpm: u32,
    applied: Option<Applied>,
}

impl Governor {
    pub fn new(curve: Curve, down_delta_c: f32, min_dwell: Duration, step_rpm: u32) -> Self {
        Self {
            curve,
            down_delta_c: down_delta_c.max(0.0),
            min_dwell,
            step_rpm: step_rpm.max(1),
            applied: None,
        }
    }

    /// Rounds the target to the hardware step. Rounds UP deliberately, so
    /// rounding error always lands on the side of more cooling.
    fn quantize(&self, target: Target) -> Target {
        target.map(|rpm| rpm.div_ceil(self.step_rpm) * self.step_rpm)
    }

    pub fn curve(&self) -> &Curve {
        &self.curve
    }

    pub fn current(&self) -> Option<Target> {
        self.applied.map(|a| a.target)
    }

    /// What should happen at this temperature?
    ///
    /// `None` -> no change (keep the current setpoint).
    /// `Some(target)` -> apply it.
    pub fn decide(&mut self, temp_c: f32, now: Instant) -> Option<Target> {
        let want = self.quantize(self.curve.target(temp_c));

        let Some(applied) = self.applied else {
            return Some(self.commit(temp_c, want, now));
        };

        if want == applied.target {
            return None;
        }

        // More cooling: immediately.
        if cooling_rank(want) > cooling_rank(applied.target) {
            return Some(self.commit(temp_c, want, now));
        }

        // Less cooling: both conditions must hold.
        let cooled_enough = temp_c <= applied.temp_c - self.down_delta_c;
        let waited_enough = now.duration_since(applied.at) >= self.min_dwell;
        if cooled_enough && waited_enough {
            return Some(self.commit(temp_c, want, now));
        }
        None
    }

    fn commit(&mut self, temp_c: f32, target: Target, now: Instant) -> Target {
        self.applied = Some(Applied {
            temp_c,
            target,
            at: now,
        });
        target
    }

    /// Called when falling back to safe mode, so the next decision starts
    /// fresh instead of being held back by hysteresis against a stale state.
    pub fn reset(&mut self) {
        self.applied = None;
    }
}

/// OMEN Gaming Hub's own fan curve, captured in Phase 1 §6.3 from the
/// `profiles.json` it ships.
///
/// A lookup table at 5 C granularity rather than a continuous curve, so it is
/// reproduced point for point and read with [`Interpolation::Step`]. The
/// duplicate values are deliberate: this is the table as measured, not a
/// simplification of it.
///
/// | CPU C | 50 | 55 | 60 | 65 | 70 | 75 | 80 | 85 | 90 |
/// |---|---|---|---|---|---|---|---|---|---|
/// | hundreds of RPM | 18 | 18 | 18 | 18 | 24 | 24 | 24 | 24 | 33 |
///
/// Two things are ours rather than HP's, because the table does not cover
/// them:
///
/// * **Below 50 C** the table says nothing, so the fans are left alone. The
///   machine is silent at idle, which is what it does from the factory
///   (measured in Phase 2: 0 RPM at 45 C).
/// * **Above 90 C** the table stops, so 3300 RPM is held. HP lets the CPU
///   throttle rather than spinning faster; the critical cutout at 97 C is
///   what catches a genuine runaway.
pub fn default_curve() -> Curve {
    let p = |temp_c: f32, rpm: u32| Point { temp_c, rpm };
    Curve::with_interpolation(
        vec![
            p(45.0, 0),
            p(50.0, 1800),
            p(55.0, 1800),
            p(60.0, 1800),
            p(65.0, 1800),
            p(70.0, 2400),
            p(75.0, 2400),
            p(80.0, 2400),
            p(85.0, 2400),
            p(90.0, 3300),
        ],
        Interpolation::Step,
    )
    .expect("the built-in default curve must be valid")
}

/// What a curve of its own can follow, next to the main one.
///
/// OMEN Gaming Hub's custom fan control draws three curves - CPU, GPU and the
/// palm rest - and runs the fans at whichever asks for most. Here the main
/// curve follows the hotter of CPU and GPU until the GPU is given its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Gpu,
    Surface,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Surface => "surface",
        }
    }

    /// Where [`HOT_FLOOR_RPM`] begins for this source.
    pub fn hot_from_c(self) -> f32 {
        match self {
            Self::Gpu => HOT_FROM_C,
            Self::Surface => 50.0,
        }
    }

    /// The Hub's own starting table for this source, on 8D24.
    ///
    /// As with [`default_curve`], the idle region is ours: the Hub's table
    /// holds 1800 RPM all the way down (the palm rest's from 30 C, which a
    /// laptop is always above), and the machine would never be silent.
    pub fn hub_curve(self) -> Curve {
        let p = |temp_c: f32, rpm: u32| Point { temp_c, rpm };
        let points = match self {
            Self::Gpu => vec![
                p(45.0, 0),
                p(50.0, 1800),
                p(55.0, 1800),
                p(60.0, 1800),
                p(65.0, 1800),
                p(70.0, 2400),
                p(75.0, 2400),
                p(80.0, 3300),
                p(85.0, 3300),
                p(90.0, 3300),
            ],
            Self::Surface => vec![
                p(45.0, 0),
                p(50.0, 2400),
                p(55.0, 3000),
                p(60.0, 3300),
                p(65.0, 3300),
                p(70.0, 3300),
            ],
        };
        Curve::with_interpolation(points, Interpolation::Step)
            .expect("the built-in source curves must be valid")
    }
}

/// The least a hand-drawn curve may ask for once it is hot: the lower bound
/// the Hub's editor holds a CPU or GPU point to from 75 C up, on 8D24 and
/// 8E35 alike.
pub const HOT_FLOOR_RPM: u32 = 2900;
/// Where that begins for the CPU and the GPU.
pub const HOT_FROM_C: f32 = 75.0;

/// Raises a drawn curve to the Hub's lower bounds: `min_rpm` wherever the
/// fans turn at all, and [`HOT_FLOOR_RPM`] from `hot_from` up.
///
/// Raised rather than refused, which is what the Hub's editor does with a
/// point dragged too low. A curve whose points happen to straddle `hot_from`
/// gets one there, or it would hold its last cool value into the hot region.
///
/// For curves people draw. The built-in tables are HP's own and dip under the
/// bound (2400 RPM at 75-85 C) - the Hub runs them as they are too, and only
/// applies the bound once somebody edits one.
pub fn raise_to_floor(curve: &Curve, hot_from: f32, min_rpm: u32, max_rpm: u32) -> Result<Curve> {
    let floor = HOT_FLOOR_RPM.min(max_rpm);
    let mut points: Vec<Point> = curve
        .points()
        .iter()
        .map(|p| Point {
            temp_c: p.temp_c,
            rpm: if p.temp_c >= hot_from {
                p.rpm.max(floor)
            } else if p.rpm != 0 {
                p.rpm.max(min_rpm)
            } else {
                0
            },
        })
        .collect();
    let raised = Curve::with_interpolation(points.clone(), curve.interpolation())?;
    if raised.target(hot_from).unwrap_or(0) < floor {
        points.push(Point {
            temp_c: hot_from,
            rpm: floor,
        });
    }
    Curve::with_interpolation(points, curve.interpolation())
}

/// Whether these are the points of a curve that ships with this project.
pub fn is_built_in(points: &[Point]) -> bool {
    PRESETS
        .iter()
        .filter_map(|(name, _)| preset(name))
        .chain([Source::Gpu.hub_curve(), Source::Surface.hub_curve()])
        .any(|c| c.points() == points)
}

/// A curve as one line of text, for pasting into a chat window.
///
/// Why this exists: curves get shared, and the two obvious ways both fail.
/// A screenshot cannot be loaded back. A config file fragment is four lines
/// with indentation that chat clients mangle, and nobody can tell whether it
/// arrived intact.
///
/// The format is deliberately readable rather than packed - somebody should
/// be able to see what a code does before running it:
///
/// ```text
/// omen1:s:45=0,55=18,75=24,92=36:3f
/// ```
///
/// `omen1` is the format version, `s`/`l` is step or linear interpolation,
/// then `temperature=RPM in hundreds` pairs, then a checksum. The RPM unit is
/// hundreds because the EC's own fan target is (Phase 1 §3.2), so nothing is
/// lost by it.
///
/// The checksum is the one part that is not decoration: a code that arrives
/// truncated or with a character eaten would otherwise import as a different,
/// plausible-looking curve. Two hex digits catch that without making the code
/// look like a hash.
pub mod code {
    use super::{Curve, Interpolation, Point, EC_STEP_RPM};
    use crate::error::{Error, Result};

    const PREFIX: &str = "omen1";

    pub fn encode(curve: &Curve) -> String {
        let body = format!(
            "{PREFIX}:{}:{}",
            match curve.interpolation() {
                Interpolation::Step => "s",
                Interpolation::Linear => "l",
            },
            curve
                .points()
                .iter()
                // The temperature in full: 72.4 and 72.6 rounded are one
                // temperature twice. The speed up, as the governor does.
                .map(|p| format!("{}={}", p.temp_c, p.rpm.div_ceil(EC_STEP_RPM)))
                .collect::<Vec<_>>()
                .join(",")
        );
        let sum = checksum(&body);
        format!("{body}:{sum:02x}")
    }

    pub fn decode(text: &str) -> Result<Curve> {
        let text = text.trim();
        // Pasted codes arrive wrapped in backticks, quotes or a stray
        // trailing full stop more often than not.
        let text = text.trim_matches(|c: char| c == '`' || c == '"' || c == '\'' || c == '.');

        let mut parts = text.split(':');
        let prefix = parts.next().unwrap_or_default();
        if !prefix.eq_ignore_ascii_case(PREFIX) {
            return Err(Error::Curve(format!(
                "this does not look like a curve code (it should start with {PREFIX}:)"
            )));
        }
        let interpolation = match parts.next() {
            Some("s") => Interpolation::Step,
            Some("l") => Interpolation::Linear,
            Some(other) => {
                return Err(Error::Curve(format!(
                    "unknown interpolation {other:?} in the code (s or l)"
                )))
            }
            None => return Err(Error::Curve("the code is incomplete".into())),
        };
        let Some(points) = parts.next() else {
            return Err(Error::Curve("the code has no points".into()));
        };
        let Some(sum) = parts.next() else {
            return Err(Error::Curve(
                "the code has no checksum - it was probably cut short".into(),
            ));
        };

        let body = format!(
            "{PREFIX}:{}:{points}",
            match interpolation {
                Interpolation::Step => "s",
                Interpolation::Linear => "l",
            }
        );
        let want = u8::from_str_radix(sum.trim(), 16)
            .map_err(|_| Error::Curve(format!("{sum:?} is not a checksum")))?;
        if checksum(&body) != want {
            return Err(Error::Curve(
                "the checksum does not match - the code was altered or cut short in transit".into(),
            ));
        }

        let mut parsed = Vec::new();
        for pair in points.split(',') {
            let (temp, rpm) = pair
                .split_once('=')
                .ok_or_else(|| Error::Curve(format!("{pair:?} is not a temperature=speed pair")))?;
            let temp_c: f32 = temp
                .trim()
                .parse()
                .map_err(|_| Error::Curve(format!("{temp:?} is not a temperature")))?;
            let hundreds: u32 = rpm
                .trim()
                .parse()
                .map_err(|_| Error::Curve(format!("{rpm:?} is not a speed")))?;
            parsed.push(Point {
                temp_c,
                rpm: hundreds.saturating_mul(EC_STEP_RPM),
            });
        }

        // Curve::with_interpolation is the only validator; a code is not a
        // way around the rules an edited file has to obey.
        Curve::with_interpolation(parsed, interpolation)
    }

    /// Sum of the bytes. Not a cryptographic anything - it catches a paste
    /// that lost its tail, which is the failure this format actually has.
    fn checksum(body: &str) -> u8 {
        body.bytes().fold(0u8, |acc, b| acc.wrapping_add(b))
    }
}

/// Named curves, for switching without drawing one.
///
/// "default" is HP's own table and is the only one here that claims to be:
/// the other two are ours, built by moving HP's thresholds rather than by
/// inventing speeds. Quiet holds the quiet part of the range further up the
/// scale; Performance starts the ramp earlier and ends higher. Both stay
/// under the critical cutout, because a preset that cannot be selected is
/// not a preset.
pub const PRESETS: &[(&str, &str)] = &[
    ("quiet", "Stays silent longer, and never goes past 3300 RPM"),
    ("default", "OMEN Gaming Hub's own table"),
    ("performance", "Ramps earlier and ends at full speed"),
];

/// Not a curve but a name a rule can give in place of one: OMEN Gaming Hub's
/// own per-mode tables (hubfan.rs) drive the fans while the rule is in
/// force, whatever `fan.algorithm` says.
pub const HUB: &str = "hub";

/// Whether a rule may name this as its curve: a preset, or the Hub's tables.
pub fn is_rule_curve(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(HUB) || preset(name).is_some()
}

/// How a rule's curve reads in a one-line summary.
pub fn rule_curve_label(name: &str) -> String {
    if name.trim().eq_ignore_ascii_case(HUB) {
        "OMEN Gaming Hub fan".into()
    } else {
        format!("{name} curve")
    }
}

pub fn preset(name: &str) -> Option<Curve> {
    let p = |temp_c: f32, rpm: u32| Point { temp_c, rpm };

    let points = match name.trim().to_ascii_lowercase().as_str() {
        "default" | "hp" | "omen" => return Some(default_curve()),

        // The fans stay off ten degrees further up than stock, and the steps
        // above that are HP's own, one threshold later. Nothing new is being
        // claimed about the hardware - only that noise is being traded for
        // temperature, which is what a quiet preset is.
        "quiet" | "silent" => vec![
            p(55.0, 0),
            p(65.0, 1800),
            p(75.0, 1800),
            p(80.0, 2400),
            p(85.0, 2400),
            p(90.0, 3300),
        ],

        // The other direction: never off, and the top of the range is
        // actually used. 4800 is the maximum the EC accepts (Phase 1 3.2).
        "performance" | "perf" => vec![
            p(45.0, 1800),
            p(55.0, 2400),
            p(65.0, 3000),
            p(75.0, 3600),
            p(85.0, 4200),
            p(92.0, 4800),
        ],

        _ => return None,
    };

    Curve::with_interpolation(points, Interpolation::Step).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c() -> Curve {
        default_curve()
    }

    #[test]
    fn a_code_keeps_fractions_and_never_rounds_a_speed_down() {
        let p = |temp_c, rpm| Point { temp_c, rpm };
        let curve = Curve::new(vec![p(72.4, 1850), p(72.6, 2400)]).unwrap();
        let back = code::decode(&code::encode(&curve)).unwrap();
        assert_eq!(back.points(), &[p(72.4, 1900), p(72.6, 2400)]);
    }

    #[test]
    fn every_preset_is_a_valid_curve() {
        for (name, _) in PRESETS {
            let curve = preset(name).unwrap_or_else(|| panic!("{name} is not a curve"));
            assert!(curve.points().len() >= 2);
            // Below the critical cutout's default, or the daemon would
            // refuse to save it and the button would do nothing.
            let top = curve.points().last().unwrap().temp_c;
            assert!(top < 97.0, "{name} goes to {top} C");
        }
    }

    #[test]
    fn quiet_is_quieter_than_default_and_performance_is_not() {
        let quiet = preset("quiet").unwrap();
        let perf = preset("performance").unwrap();
        let stock = default_curve();
        // At a temperature where the stock table has already started the
        // fans, quiet has not and performance is ahead.
        assert_eq!(quiet.target(52.0), None);
        assert!(stock.target(52.0).is_some());
        assert!(perf.target(52.0) >= stock.target(52.0));
    }

    #[test]
    fn an_unknown_preset_is_none() {
        assert!(preset("loud").is_none());
        // The Hub's tables are a rule's choice, not a curve to draw.
        assert!(preset(HUB).is_none());
        assert!(is_rule_curve("hub") && is_rule_curve("Hub") && is_rule_curve("quiet"));
        assert!(!is_rule_curve("loud"));
        assert_eq!(rule_curve_label("hub"), "OMEN Gaming Hub fan");
        assert_eq!(rule_curve_label("quiet"), "quiet curve");
    }

    fn drawn(points: &[(f32, u32)], how: Interpolation) -> Curve {
        let points = points
            .iter()
            .map(|&(temp_c, rpm)| Point { temp_c, rpm })
            .collect();
        Curve::with_interpolation(points, how).unwrap()
    }

    #[test]
    fn a_drawn_curve_never_runs_slow_when_hot() {
        for how in [Interpolation::Step, Interpolation::Linear] {
            for points in [
                &[(45.0, 0), (60.0, 1800), (90.0, 1800)][..],
                // No point in the hot region at all.
                &[(40.0, 0), (60.0, 1000)],
                // Straddling it, and one right on it.
                &[(70.0, 2000), (80.0, 3000)],
                &[(70.0, 3500), (75.0, 3500), (90.0, 4800)],
                &[(76.0, 0), (90.0, 0)],
            ] {
                let c = raise_to_floor(&drawn(points, how), HOT_FROM_C, 1800, 4800).unwrap();
                for t in 750..1100 {
                    let t = t as f32 / 10.0;
                    assert!(
                        c.target(t).unwrap_or(0) >= HOT_FLOOR_RPM,
                        "{points:?} at {t}"
                    );
                }
                for t in 0..75 {
                    assert!(c.target(t as f32).is_none_or(|r| r >= 1800));
                }
            }
        }
    }

    #[test]
    fn a_curve_already_above_the_floor_is_left_alone() {
        let ok = drawn(
            &[(45.0, 0), (60.0, 2000), (75.0, 3000), (90.0, 4800)],
            Interpolation::Step,
        );
        let same = raise_to_floor(&ok, HOT_FROM_C, 1800, 4800).unwrap();
        assert_eq!(same.points(), ok.points());
    }

    #[test]
    fn the_shipped_curves_are_recognised() {
        assert!(is_built_in(default_curve().points()));
        assert!(is_built_in(preset("quiet").unwrap().points()));
        assert!(is_built_in(Source::Surface.hub_curve().points()));
        let mut edited = default_curve().points().to_vec();
        edited[3].rpm += 100;
        assert!(!is_built_in(&edited));
    }

    #[test]
    fn lower_region_is_automatic() {
        // OGH's table starts at 50 C; below that the fans are left alone.
        assert_eq!(c().target(30.0), None);
        assert_eq!(c().target(44.9), None);
        assert_eq!(c().target(47.0), None);
    }

    #[test]
    fn above_the_top_holds_the_last_point() {
        // HP's table stops at 90 C / 3300 RPM. Above that it lets the CPU
        // throttle; the critical cutout is what catches a real runaway.
        assert_eq!(c().target(90.0), Some(3300));
        assert_eq!(c().target(120.0), Some(3300));
    }

    #[test]
    fn the_default_matches_ogh_point_for_point() {
        // Phase 1 §6.3, from the profiles.json OMEN Gaming Hub ships.
        for (temp, rpm) in [
            (50.0, 1800),
            (55.0, 1800),
            (60.0, 1800),
            (65.0, 1800),
            (70.0, 2400),
            (75.0, 2400),
            (80.0, 2400),
            (85.0, 2400),
            (90.0, 3300),
        ] {
            assert_eq!(c().target(temp), Some(rpm), "at {temp} C");
        }
    }

    #[test]
    fn step_holds_until_the_next_point() {
        // The value is held, not ramped: at 69.9 C OGH still says 1800, and
        // interpolating would have said 2100 - quieter than stock, which is
        // the opposite of matching it.
        assert_eq!(c().target(69.9), Some(1800));
        assert_eq!(c().target(70.0), Some(2400));
        assert_eq!(c().target(89.9), Some(2400));
    }

    #[test]
    fn linear_still_interpolates_when_asked() {
        let curve = Curve::with_interpolation(
            vec![
                Point {
                    temp_c: 70.0,
                    rpm: 1800,
                },
                Point {
                    temp_c: 80.0,
                    rpm: 2400,
                },
            ],
            Interpolation::Linear,
        )
        .unwrap();
        assert_eq!(curve.target(75.0), Some(2100));
    }

    #[test]
    fn leaving_the_automatic_region_does_not_interpolate() {
        // Linear mode cannot interpolate out of the idle region - 0 is a
        // mode, not an RPM value - so the upper point applies throughout.
        let curve = Curve::with_interpolation(
            vec![
                Point {
                    temp_c: 60.0,
                    rpm: 0,
                },
                Point {
                    temp_c: 70.0,
                    rpm: 1800,
                },
            ],
            Interpolation::Linear,
        )
        .unwrap();
        assert_eq!(curve.target(65.0), Some(1800));
    }

    #[test]
    fn decreasing_rpm_is_rejected() {
        let bad = Curve::new(vec![
            Point {
                temp_c: 60.0,
                rpm: 3000,
            },
            Point {
                temp_c: 70.0,
                rpm: 2000,
            },
        ]);
        assert!(bad.is_err());
    }

    #[test]
    fn automatic_region_in_the_middle_is_rejected() {
        let bad = Curve::new(vec![
            Point {
                temp_c: 60.0,
                rpm: 1800,
            },
            Point {
                temp_c: 70.0,
                rpm: 0,
            },
        ]);
        assert!(bad.is_err());
    }

    #[test]
    fn heating_applies_immediately() {
        let mut g = Governor::new(c(), 5.0, Duration::from_secs(30), EC_STEP_RPM);
        let t0 = Instant::now();
        assert_eq!(g.decide(40.0, t0), Some(None));
        // Suddenly hot: step up without waiting.
        assert_eq!(g.decide(80.0, t0), Some(Some(2400)));
    }

    #[test]
    fn cooling_needs_both_hysteresis_and_dwell() {
        let mut g = Governor::new(c(), 5.0, Duration::from_secs(30), EC_STEP_RPM);
        let t0 = Instant::now();
        g.decide(80.0, t0);

        // Dropped 2 C, not enough hysteresis -> no change.
        assert_eq!(g.decide(78.0, t0 + Duration::from_secs(60)), None);
        // Dropped 12 C but the dwell has not elapsed -> still nothing.
        assert_eq!(g.decide(68.0, t0 + Duration::from_secs(5)), None);
        // Both satisfied -> step down to the 65 C entry.
        assert_eq!(
            g.decide(68.0, t0 + Duration::from_secs(60)),
            Some(Some(1800))
        );
    }

    #[test]
    fn small_heating_produces_no_writes() {
        // Slow warm-up must not write a new setpoint every 0.1 C: the EC's
        // step is 100 RPM and the values in between land in the same place.
        let mut g = Governor::new(c(), 5.0, Duration::from_secs(30), EC_STEP_RPM);
        let t0 = Instant::now();
        g.decide(70.0, t0);

        let mut writes = 0;
        // 70.0 -> 74.9 over 50 samples, all inside the same table entry.
        for i in 0..50 {
            let temp = 70.0 + i as f32 * 0.1;
            if g.decide(temp, t0 + Duration::from_secs(i * 2)).is_some() {
                writes += 1;
            }
        }
        // A step curve holds one value across the whole entry, so a slow
        // warm-up inside it should produce nothing at all.
        assert_eq!(writes, 0, "produced {writes} writes inside one entry");
    }

    #[test]
    fn quantization_rounds_up() {
        let g = Governor::new(c(), 5.0, Duration::from_secs(30), EC_STEP_RPM);
        assert_eq!(g.quantize(Some(1801)), Some(1900));
        assert_eq!(g.quantize(Some(1800)), Some(1800));
        assert_eq!(g.quantize(None), None);
    }

    #[test]
    fn no_hunting() {
        // A temperature oscillating around a threshold must not change the
        // setpoint on every tick.
        let mut g = Governor::new(c(), 5.0, Duration::from_secs(30), EC_STEP_RPM);
        let t0 = Instant::now();
        g.decide(70.0, t0);

        let mut changes = 0;
        for i in 0..100 {
            let temp = if i % 2 == 0 { 69.5 } else { 70.5 };
            if g.decide(temp, t0 + Duration::from_secs(i * 10)).is_some() {
                changes += 1;
            }
        }
        assert!(changes <= 2, "changed {changes} times around the threshold");
    }

    #[test]
    fn a_curve_survives_a_round_trip_through_a_code() {
        let curve = preset("quiet").unwrap();
        let text = code::encode(&curve);
        assert!(text.starts_with("omen1:s:"), "{text}");
        let back = code::decode(&text).unwrap();
        assert_eq!(back.points(), curve.points());
        assert_eq!(back.interpolation(), curve.interpolation());
    }

    #[test]
    fn interpolation_travels_with_the_code() {
        let curve = Curve::with_interpolation(
            vec![
                Point {
                    temp_c: 50.0,
                    rpm: 0,
                },
                Point {
                    temp_c: 80.0,
                    rpm: 4000,
                },
            ],
            Interpolation::Linear,
        )
        .unwrap();
        let back = code::decode(&code::encode(&curve)).unwrap();
        assert_eq!(back.interpolation(), Interpolation::Linear);
    }

    #[test]
    fn a_truncated_code_is_refused_rather_than_guessed_at() {
        let text = code::encode(&preset("performance").unwrap());
        // The failure this format actually has: a chat client eats the tail.
        let cut = &text[..text.len() - 6];
        let err = code::decode(cut).unwrap_err().to_string();
        assert!(
            err.contains("cut short") || err.contains("checksum"),
            "{err}"
        );
    }

    #[test]
    fn a_code_wrapped_in_backticks_still_works() {
        let text = format!("`{}`", code::encode(&default_curve()));
        assert!(code::decode(&text).is_ok());
    }

    #[test]
    fn a_code_cannot_smuggle_in_a_curve_a_file_would_be_refused_for() {
        // Descending speeds are invalid wherever they come from.
        let bad = code::encode(
            &Curve::new(vec![
                Point {
                    temp_c: 50.0,
                    rpm: 1800,
                },
                Point {
                    temp_c: 70.0,
                    rpm: 2400,
                },
            ])
            .unwrap(),
        )
        .replace("50=18,70=24", "50=24,70=18");
        // Re-checksummed by hand would be needed to get past the first gate,
        // so this asserts only that it does not produce a curve.
        assert!(code::decode(&bad).is_err());
    }

    #[test]
    fn something_that_is_not_a_code_says_so() {
        let err = code::decode("45:0,55:1800").unwrap_err().to_string();
        assert!(err.contains("omen1"), "{err}");
    }
}
