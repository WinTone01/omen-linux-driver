//! `omend` - fan curve service for the OMEN 16-ap0xxx.
//!
//! Why a daemon is needed: Phase 1 §6.4 established that HP's "Auto" fan curve
//! does not live in the EC but runs in the Windows application - OGH writes
//! the WMI 0x2E setpoint periodically. So `hp-wmi` on its own does not give
//! you automatic fan control; something has to run the curve. This is that.
//!
//! The EC *does* have an automatic mode of its own and it is not bad (Phase 2:
//! fan-stop at 45 C, 2400 RPM at 58 C). So we leave the lower part of the
//! curve to it and only take over when we want more.

mod appwatch;
mod guard;
mod hotkey;
mod keymap;
mod lighting;
mod powerctl;
mod server;
mod shared;
mod takeover;
mod triggerwatch;

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use log::{debug, error, info, warn};

use omen_core::config::{Config, FanAlgorithm};
use omen_core::curve::{Governor, Source};
use omen_core::fan::Fan;
use omen_core::gpu;
use omen_core::ipc::{ControlMode, CurveSpec, Snapshot};
use omen_core::power::PowerRule;
use omen_core::profile::PlatformProfile;
use omen_core::thermal::Thermal;

use crate::guard::AutoRestore;
use crate::shared::Shared;

const USAGE: &str = "\
omend - fan curve service for the OMEN 16-ap0xxx

USAGE:
    omend [OPTIONS]

OPTIONS:
    -c, --config <PATH>  Configuration file (default: /etc/omen/omend.toml)
        --dry-run        Write nothing; log what would be done
        --once           Run a single iteration and exit (for diagnostics)
        --restore-auto   Return the fan to automatic and exit (systemd ExecStopPost)
        --check-machine  Exit 0 if this is the machine it was installed on, 1 if
                         not (systemd ExecCondition)
        --record-machine Record this machine as the one it belongs to (root);
                         refused on anything but an OMEN or Victus without --force
    -h, --help           Show this text

EXAMPLE:
    omend --dry-run --once        # safe: changes nothing
";

struct Args {
    config: std::path::PathBuf,
    dry_run: bool,
    once: bool,
    restore_auto: bool,
    check_machine: bool,
    record_machine: bool,
    force: bool,
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        config: Config::default_path(),
        dry_run: false,
        once: false,
        restore_auto: false,
        check_machine: false,
        record_machine: false,
        force: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-c" | "--config" => args.config = it.next().context("--config expects a path")?.into(),
            "--dry-run" => args.dry_run = true,
            "--once" => args.once = true,
            "--restore-auto" => args.restore_auto = true,
            "--check-machine" => args.check_machine = true,
            "--record-machine" => args.record_machine = true,
            "--force" => args.force = true,
            other => anyhow::bail!("unknown option: {other}\n\n{USAGE}"),
        }
    }
    Ok(Some(args))
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_secs()
        .init();

    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    // Before anything else, and with its own exit code: systemd's
    // ExecCondition skips the unit on 1-254 and fails it on anything else, so
    // a refusal here is "not this machine", never "broken".
    if args.check_machine {
        let verdict = omen_core::machine::check();
        if verdict.allowed() {
            return ExitCode::SUCCESS;
        }
        info!("{}", verdict.describe());
        return ExitCode::from(1);
    }
    if args.record_machine {
        return match record_machine(args.force) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!("{e:#}");
                ExitCode::FAILURE
            }
        };
    }

    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<()> {
    // Safety rule 1, third door: on SIGKILL `Drop` does not run. systemd
    // ExecStopPost calls this, so the fan returns to automatic no matter how
    // the daemon died. It deliberately ignores the configuration - a broken
    // file must not make the recovery step fail. It ignores the machine
    // record for the same reason: a record rewritten while the daemon held
    // the fan must not leave the fan in manual mode on the way out.
    if args.restore_auto {
        // Before the fan, which may not be there.
        let _ = omen_core::limits::set_fn_p_unleashed(false);
        keymap::restore();
        let fan = match Fan::discover(
            omen_core::fan::DEFAULT_MIN_RPM,
            omen_core::fan::DEFAULT_MAX_RPM,
        ) {
            Ok(fan) => fan,
            // systemd runs ExecStopPost after an ExecCondition skip too. On
            // another computer there is no fan to hand back, and an error
            // there would read as a fault on a unit that never started.
            // Only the absence of a fan is excused: one that exists is
            // parked whatever the record says.
            Err(_) if !omen_core::machine::check().allowed() => return Ok(()),
            Err(e) => return Err(e).context("fan not found"),
        };
        // Same decision as the in-process exit path, and the same code, so
        // the two cannot drift apart. Defaults rather than the config file:
        // a broken config must not make the recovery step fail.
        guard::park(
            &fan,
            Thermal::discover().ok().as_ref(),
            omen_core::config::SafetyConfig::default().stall_temp_c,
        );
        return Ok(());
    }

    // The unit's ExecCondition asks this already; asked again for a daemon
    // started by hand, or by a unit file older than the condition. Exit 0,
    // not an error: Restart=on-failure must not keep trying a machine that
    // will never be the right one.
    let verdict = omen_core::machine::check();
    if !verdict.allowed() {
        warn!("{}", verdict.describe());
        if let Some(remedy) = verdict.remedy(&omen_core::machine::Dmi::read()) {
            warn!("{remedy}");
        }
        return Ok(());
    }
    info!("machine: {}", verdict.describe());

    let cfg = Config::load(&args.config).with_context(|| {
        format!(
            "could not read the configuration: {}",
            args.config.display()
        )
    })?;

    let thermal = Thermal::discover().context("no temperature source found")?;

    // A machine without a fan setpoint is not a reason to refuse to start.
    // The profile, the automation, the lighting and the graph all work
    // without one, and on an OMEN whose board is not in hp-wmi's DMI table
    // that is most of this project - refusing would hand those users nothing
    // for a missing line in a table. What we do NOT do is pretend: the mode
    // reads as unavailable, every fan request is answered with why, and the
    // curve is not run.
    let caps = omen_core::caps::Caps::detect();
    info!("this machine: {}", caps.confidence());
    let fan = match Fan::discover(cfg.fan.min_rpm, cfg.fan.max_rpm) {
        Ok(fan) => {
            info!(
                "hwmon: {}  fan range: {}-{} RPM  step: {} RPM  interval: {}s",
                fan.hwmon_path().display(),
                fan.min_rpm(),
                fan.max_rpm(),
                cfg.fan.step_rpm,
                cfg.fan.interval_secs
            );
            Some(fan)
        }
        Err(e) => {
            warn!("no fan control on this machine: {e}");
            warn!(
                "running in {} mode - {}",
                caps.level(),
                caps.level().describe()
            );
            if let Some(remedy) = caps.remedy() {
                warn!("{remedy}");
            }
            None
        }
    };
    info!(
        "temperature sources: {}",
        thermal
            .sensors
            .iter()
            .map(|s| s.label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    // Without the dGPU the curve is blind to most of the heat a game makes,
    // and the only symptom is fans that stay quiet while the machine cooks.
    // Worth saying out loud rather than leaving to be discovered.
    if !thermal.has_dgpu() {
        warn!(
            "the discrete GPU is not being watched - omen-kbd-rgb 0.2.0 publishes it as \
             hwmon, or load 'ec_sys' read-only (modprobe ec_sys write_support=0); without \
             it the curve only follows the CPU"
        );
    }

    // If hp-wmi is not among the profile handlers the 8D24 patch did not take
    // effect. The fan may still work, but we want to know.
    if !PlatformProfile::hp_wmi_active() {
        warn!("hp-wmi is not among the platform profile handlers - the 8D24 patch may be missing");
    }

    let read_only = args.dry_run || !cfg.fan.enabled;
    shared::set_read_only(read_only, args.dry_run);
    if !cfg.fan.enabled {
        warn!("fan.enabled = false - the curve is not being run, only observed");
    }
    if args.dry_run {
        warn!("--dry-run: nothing will be written");
    }

    let hot_above_c = cfg.safety.stall_temp_c;
    let has_fan = fan.is_some();
    // The guard gets the sources found above: discovering them again could
    // come back empty if a hwmon went away in between.
    let guard_thermal = thermal.clone();
    let mut rt = Runtime::new(fan.clone(), thermal, cfg, read_only, &args.config)?;
    rt.caps = Some(caps);
    if has_fan {
        rt.log_curve();
    }
    rt.apply_startup_profile();

    // Nothing to restore on exit when nothing was ever driven.
    let mut keeper = fan.map(|fan| AutoRestore::new(fan, guard_thermal, hot_above_c));
    if read_only {
        if let Some(keeper) = keeper.as_mut() {
            keeper.disarm();
        }
    }

    let shared = Shared::new();
    // A single diagnostic iteration does not open a socket. --dry-run does:
    // changing the mode and watching what would happen is exactly what
    // dry-run is for. Use OMEND_SOCKET to avoid clashing with a real daemon.
    if !args.once {
        server::spawn(shared.clone(), args.config.clone())?;
    }

    // Effects are a long-running thing, so a single diagnostic pass does not
    // start one. --dry-run does not either: the flag means "write nothing".
    let lights = (!args.once && !args.dry_run)
        .then(|| lighting::Lighting::start(rt.cfg.lighting.clone()))
        .flatten();

    // The OMEN key. Not for --once, which is a single diagnostic pass, and
    // not for --dry-run, which promises to write nothing.
    //
    // Shared rather than copied so that editing the configuration changes
    // what the key does at the next press, not the next boot.
    let omen_key = Arc::new(Mutex::new(rt.cfg.automation.omen_key));
    if !args.once && !args.dry_run {
        hotkey::spawn(Arc::clone(&omen_key));
    }

    // What the backlight rule last asked for, so it is only asked again when
    // the answer changes.
    let mut backlight_state: Option<bool> = None;
    // The program's keyboard colours, last handed to the lighting thread.
    let mut zones_state = None;

    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(sig, Arc::clone(&stop))
            .with_context(|| format!("could not install a handler for signal {sig}"))?;
    }

    // Keys with something else to do. Not for --once and --dry-run, like the
    // OMEN key above.
    let mut keys = (!args.once && !args.dry_run).then(keymap::Keys::default);

    loop {
        rt.tick(&shared, &args.config);
        if let Some(Err(e)) = keys.as_mut().map(|k| k.tick()) {
            rt.problem(format!("keys: {e}"));
        }
        *omen_key.lock().unwrap_or_else(|e| e.into_inner()) = rt.cfg.automation.omen_key;

        if let (Some(lights), Some(cfg)) = (lights.as_ref(), rt.take_lighting_change()) {
            lights.update(cfg);
        }

        // The keyboard follows the power source, when asked to. Edge-driven
        // like the rest of the power rule: someone who turns the backlight
        // back on while on battery should be able to keep it on.
        let want_backlight = rt.backlight_wanted();
        if want_backlight != backlight_state {
            // The setting being switched off ends the rule: a keyboard it had
            // darkened is lit again.
            if let Some(lights) = lights.as_ref() {
                lights.backlight(want_backlight.unwrap_or(true));
            }
            backlight_state = want_backlight;
        }

        let want_zones = rt.wanted_zones();
        if want_zones != zones_state {
            if let Some(lights) = lights.as_ref() {
                lights.hold(want_zones);
            }
            zones_state = want_zones;
        }

        rt.remember_zones(lights.as_ref(), &args.config);

        if args.once || stop.load(Ordering::Relaxed) {
            break;
        }
        // Wait until the next sample. A request wakes us early; the slicing is
        // there so we can check the signal flag (SIGTERM cannot be delivered
        // through the condvar).
        let deadline = Instant::now() + rt.cfg.interval();
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            shared.wait_until(deadline, Duration::from_millis(200));
            if shared.has_pending() {
                break;
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
    }

    info!("shutting down");
    rt.power.shutdown();
    if !read_only {
        let _ = omen_core::limits::set_fn_p_unleashed(false);
    }
    if keys.is_some() {
        keymap::restore();
    }
    let _ = std::fs::remove_file(omen_core::ipc::socket_path());
    // `keeper` drops here and returns the fan to automatic.
    Ok(())
}

/// Writes the machine record from what DMI says now.
///
/// Refused on anything but an OMEN or a Victus unless forced: this is what
/// `omenctl fix record-machine` runs, and a button that pins the
/// installation to a desktop would undo what the record is for. install.sh
/// passes --force only when it was itself forced onto such a machine.
fn record_machine(force: bool) -> Result<()> {
    use omen_core::machine::{Dmi, Identity, RECORD_PATH};

    let dmi = Dmi::read();
    let id = dmi
        .identity()
        .context("DMI does not name this machine's vendor and board")?;
    if !dmi.omen_family() && !force {
        anyhow::bail!("{id} is not an HP OMEN or Victus; not recording it (--force to insist)");
    }
    let path = std::path::Path::new(RECORD_PATH);
    match Identity::load(path) {
        Ok(Some(old)) if old == id => {
            println!("{id} is already the recorded machine");
            return Ok(());
        }
        Ok(Some(old)) => println!("was {old}"),
        _ => {}
    }
    id.save(path)?;
    println!("recorded {id} in {RECORD_PATH}");
    Ok(())
}

/// How often the keyboard's colours are compared with the remembered ones.
const ZONE_REMEMBER_EVERY: Duration = Duration::from_secs(60);

/// How often the battery's charge limit is compared with the configured one.
/// Nothing changes it quickly; this is here to catch a suspend or a driver
/// reload putting it back, not to poll for its own sake.
const CHARGE_LIMIT_EVERY: Duration = Duration::from_secs(30);

/// How many decisions are kept for the UI. At one change every few seconds
/// under a varying load, this is roughly the last hour of interesting
/// behaviour; the journal has the rest.
const HISTORY_MAX: usize = 200;

/// How many readings are kept for the graph.
///
/// At the default two-second interval this is the last half hour, which is
/// long enough to cover a game session's warm-up and the spike that made
/// somebody open the window.
const SAMPLE_MAX: usize = 900;

/// How long a fan may sit away from its setpoint before that counts as the
/// setpoint not having stuck. Long enough to cover a ramp and a tachometer
/// that lags it; short enough that a setpoint which never lands is noticed
/// while it still matters.
const DRIFT_SETTLE: Duration = Duration::from_secs(30);

/// How far from the setpoint a fan may be and still count as obeying.
///
/// Proportional, with a floor: the EC's own target is in hundreds of RPM, the
/// tachometer rounds, and a fan at 4000 RPM holds its speed less precisely
/// than one at 1800. A fifth of the setpoint or 400 RPM, whichever is more.
///
/// A setpoint of zero is its own case. The fans cannot turn slower than
/// `min_rpm` - below that they are spinning down or stopped - so anything
/// under it is the fan obeying, and only a fan still running at a real speed
/// means the request did not land.
fn drift_slack(want_rpm: u32, min_rpm: u32) -> u32 {
    if want_rpm == 0 {
        return min_rpm;
    }
    (want_rpm / 5).max(400)
}

/// How often a setpoint we already hold is written again. See apply().
const SETPOINT_KEEPALIVE: Duration = Duration::from_secs(10);

/// An active safety override: the fans have been forced to full power and
/// normal driving is suspended until the temperature comes back down.
///
/// This used to hand control to the EC instead. That was wrong, and the
/// machine demonstrated it: with `pwm1_enable = 2` the fans sat at 0 RPM
/// while the CPU climbed 78 -> 85 C in twelve seconds under load, and the
/// cutout - whose only action was to hand control to the EC - fired at 98 C
/// and changed nothing, because the fan was already there. A safety net
/// whose action is "give the problem back to whatever caused it" is not a
/// safety net. At these temperatures the only defensible action is full
/// power.
#[derive(Debug)]
struct Emergency {
    reason: String,
    /// Normal driving resumes once the temperature falls below this. `None`
    /// when the trigger was not a temperature threshold, so waiting for a big
    /// drop would make no sense.
    recover_below: Option<f32>,
    /// Full power is held at least this long, so the machine cannot flap
    /// between the override and whatever tripped it.
    hold_until: Instant,
}

/// What did we last write to the fan? Used to avoid rewriting the same value.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Applied {
    Unknown,
    /// Fans off, still under our setpoint. The bottom of the curve.
    Idle,
    /// Control handed to the EC. Only ever a deliberate user request now -
    /// the curve does not go here, because the EC does not take its curve
    /// back and the fans stay stopped while the machine heats up.
    Auto,
    Rpm(u32),
    Max,
}

struct Runtime {
    /// `None` on a machine with no `pwm1`. Everything that drives the fan
    /// checks first; nothing here invents a substitute.
    fan: Option<Fan>,
    thermal: Thermal,
    cfg: Config,
    governor: Governor,
    /// The curves the GPU and the palm rest have of their own.
    source_governors: Vec<(Source, Governor)>,
    emergency: Option<Emergency>,
    /// When the fans were first seen stopped while hot. `None` means they are
    /// either moving or the machine is cool.
    stall_since: Option<Instant>,
    mode: ControlMode,
    applied: Applied,
    read_only: bool,
    /// Set when a reload brought a new lighting configuration, so the main
    /// loop can hand it to the lighting thread. The thread is not reachable
    /// from here, and it should not be - it is not part of fan control.
    lighting_changed: bool,
    apps: appwatch::AppWatch,
    /// Rules that follow the machine's own state. Outranked by an
    /// application profile, and outranking the power rules.
    triggers: triggerwatch::TriggerWatch,
    /// Last known power source.
    on_ac: Option<bool>,
    /// The power source as the mains/battery rule sees it - mains, unless
    /// the adapter is too weak and the configuration counts that as battery.
    /// Kept apart so the rule is applied on the change rather than on every
    /// tick - otherwise it could not be overridden.
    rule_on_ac: Option<bool>,
    /// Whether the firmware counts the adapter as too weak, and when that
    /// was last asked: a WMI call, and the answer changes only with a plug.
    adapter_weak: bool,
    adapter_checked: Option<Instant>,
    /// The named curve in force, when a rule replaced the configured one.
    curve_preset: Option<String>,
    /// A dust-clearing run: full power until this passes, then back to the
    /// mode that was in force when it started.
    cleaning: Option<Instant>,
    /// When the keyboard colours were last compared with the remembered set.
    zones_checked: Instant,
    /// Set when the hardware disagrees with our last setpoint, with the
    /// details. Reported rather than only logged - see check_drift.
    drift: Option<String>,
    /// The last few setpoint decisions, for the UI. Bounded: this is a
    /// daemon that runs for weeks.
    history: std::collections::VecDeque<omen_core::ipc::Decision>,
    /// Every tick's readings, for the graph. See ipc::Sample for why this is
    /// not the same thing as the decision log.
    samples: std::collections::VecDeque<omen_core::ipc::Sample>,
    /// The most recent sensor reading, so a decision can record what drove
    /// it without the temperature being passed through four call sites.
    last_reading: Option<(String, f32)>,
    /// When the disagreement was first seen.
    drift_since: Option<Instant>,
    config_path: std::path::PathBuf,
    /// When the process list was last scanned.
    apps_scanned: Instant,
    /// When the current setpoint was last written, for the keep-alive.
    applied_at: Instant,
    /// Write the setpoint again on this pass, before the keep-alive is due.
    rewrite: bool,
    gpu: gpu::Watch,
    /// Both tachometers, read once at the top of each tick.
    ///
    /// Every read here is a WMI call into the firmware, and three separate
    /// consumers want the same pair - the stall detector, the graph and the
    /// snapshot. Reading it once and passing it around is three calls a tick
    /// rather than nine, and the staleness it costs is none that matters: the
    /// tachometer lags the setpoint by seconds anyway.
    rpms: (Option<u32>, Option<u32>),
    /// What this machine can do, detected once at startup. Not re-detected
    /// per tick: the answer changes only when a module is loaded, and the one
    /// place that matters - a fan appearing - notices for itself.
    caps: Option<omen_core::caps::Caps>,
    /// The platform profile as it was last seen, and when the machine was
    /// last hot enough for the firmware to reset it. See watch_profile.
    last_profile: Option<String>,
    hot_since: Option<Instant>,
    /// The profile a power rule just selected, and when. Another program
    /// writing over it soon afterwards gets it put back once - see
    /// watch_profile.
    power_hold: Option<(String, Instant)>,
    /// How many times the firmware has been caught resetting the profile.
    /// Reported rather than only logged: it is the kind of thing you want a
    /// number for before believing it happens.
    profile_resets: u32,
    /// The battery, when this machine has one whose charge can be limited.
    /// Looked up once: batteries do not come and go.
    battery: Option<omen_core::battery::Battery>,
    /// When the charge limit was last compared with the configured one.
    charge_checked: Instant,
    /// The profile cTGP and Dynamic Boost were last put in step with, so
    /// they are written on a change of profile rather than on every tick.
    /// Cleared on a reload, which is also what a resume does.
    boost_for: Option<String>,
    /// Hardware commands that failed, for the UI. See ipc::Problem.
    problems: std::collections::VecDeque<omen_core::ipc::Problem>,
    problem_seq: u64,
    /// Unleashed, PL1, the shared limit, the battery floor and EPP.
    power: powerctl::PowerControl,
    /// OMEN Gaming Hub's fan tables, when the configuration asks for them.
    /// Rebuilt when the profile picks a different set.
    hub: Option<omen_core::hubfan::HubFan>,
    /// Whether Feral GameMode says a game is running, and the takeover that
    /// applies its rule - the same mechanics as an application profile.
    gamemode: bool,
    game: takeover::Takeover,
    started: Instant,
}

/// A governor for each source that has a curve of its own.
fn source_governors(cfg: &Config) -> omen_core::error::Result<Vec<(Source, Governor)>> {
    let mut all = Vec::new();
    for source in [Source::Gpu, Source::Surface] {
        if let Some(curve) = cfg.source_curve(source)? {
            all.push((
                source,
                Governor::new(
                    curve,
                    cfg.fan.hysteresis_c,
                    cfg.min_dwell(),
                    cfg.fan.step_rpm,
                ),
            ));
        }
    }
    Ok(all)
}

impl Runtime {
    fn new(
        fan: Option<Fan>,
        thermal: Thermal,
        cfg: Config,
        read_only: bool,
        config_path: &std::path::Path,
    ) -> Result<Self> {
        let governor = Governor::new(
            cfg.curve()?,
            cfg.fan.hysteresis_c,
            cfg.min_dwell(),
            cfg.fan.step_rpm,
        );
        let source_governors = source_governors(&cfg)?;
        Ok(Self {
            fan,
            thermal,
            cfg,
            governor,
            source_governors,
            emergency: None,
            stall_since: None,
            mode: ControlMode::Curve,
            applied: Applied::Unknown,
            read_only,
            lighting_changed: false,
            apps: appwatch::AppWatch::new(),
            triggers: triggerwatch::TriggerWatch::new(),
            on_ac: None,
            rule_on_ac: None,
            adapter_weak: false,
            adapter_checked: None,
            curve_preset: None,
            cleaning: None,
            zones_checked: Instant::now(),
            drift: None,
            history: std::collections::VecDeque::new(),
            samples: std::collections::VecDeque::new(),
            last_reading: None,
            drift_since: None,
            config_path: config_path.to_owned(),
            // Scan on the first tick rather than one interval in: a daemon
            // starting while a game is already open should notice it.
            apps_scanned: Instant::now() - Duration::from_secs(3600),
            applied_at: Instant::now(),
            rewrite: false,
            gpu: gpu::Watch::new(),
            rpms: (None, None),
            caps: None,
            last_profile: None,
            hot_since: None,
            power_hold: None,
            profile_resets: 0,
            battery: omen_core::battery::Battery::discover(),
            // Checked on the first tick rather than one interval in.
            charge_checked: Instant::now() - CHARGE_LIMIT_EVERY,
            boost_for: None,
            problems: std::collections::VecDeque::new(),
            problem_seq: 0,
            power: powerctl::PowerControl::new(),
            hub: None,
            gamemode: false,
            game: takeover::Takeover::new(takeover::Voice::App),
            started: Instant::now(),
        })
    }

    fn reset_curves(&mut self) {
        self.governor.reset();
        for (_, g) in &mut self.source_governors {
            g.reset();
        }
    }

    fn log_curve(&self) {
        info!(
            "curve: {}",
            self.governor
                .curve()
                .points()
                .iter()
                .map(|p| if p.rpm == 0 {
                    format!("{:.0}C:auto", p.temp_c)
                } else {
                    format!("{:.0}C:{}", p.temp_c, p.rpm)
                })
                .collect::<Vec<_>>()
                .join(" -> ")
        );
    }

    fn tick(&mut self, shared: &Shared, config_path: &std::path::Path) {
        self.handle_requests(shared, config_path);
        self.check_drift();
        self.rpms = (
            self.fan.as_ref().and_then(|f| f.rpm(1).ok()),
            self.fan.as_ref().and_then(|f| f.rpm(2).ok()),
        );

        let temp = match self.thermal.hottest() {
            Ok(v) => Some(v),
            Err(e) => {
                // Safety rule 3: if the temperature cannot be read we are
                // flying blind. Full power is the only state we can be sure
                // about; the EC cannot be trusted to take over (see
                // Emergency).
                if self.emergency.is_none() && self.fan.is_some() {
                    // Nothing to compare against, so resume as soon as a
                    // reading comes back.
                    self.declare_emergency(
                        format!("no temperature could be read ({e})"),
                        None,
                        Duration::from_secs(0),
                    );
                } else if self.emergency.is_some() {
                    // guard() needs a temperature to run, so full power is
                    // held from here - and tried again if it did not take.
                    self.apply(Applied::Max, "emergency");
                }
                None
            }
        };

        self.scan_apps();
        self.scan_triggers(temp.as_ref().map(|(_, c)| *c));
        // After the two more specific rules, so a power rule cannot overwrite
        // something one of them has just applied.
        self.apply_power_rule();
        self.apply_gpu_power();
        self.apply_gpu_boost();
        self.apply_charge_limit();
        self.apply_power();
        self.watch_profile(temp.as_ref().map(|(_, c)| *c));

        self.last_reading = temp.clone();

        if let Some((label, celsius)) = &temp {
            if self.fan.is_some() && self.guard(label, *celsius) {
                self.drive(label, *celsius);
            }
        }

        self.record_sample(temp.as_ref().map(|(_, c)| *c));

        shared.publish(self.snapshot(temp));
        shared.publish_history(self.history(HISTORY_MAX));
        shared.publish_samples(self.samples.iter().copied().collect());
        shared.finish_tick();
    }

    /// Adds a decision to the log kept for the UI.
    ///
    /// Only on a change: the keep-alive rewrites the same setpoint every ten
    /// seconds, and a log of "still 2400 RPM" six times a minute would bury
    /// the moments that matter.
    fn record(&mut self, want: Applied, why: &str) {
        let (label, temp_c) = self
            .last_reading
            .clone()
            .unwrap_or_else(|| ("?".to_string(), f32::NAN));

        self.history.push_back(omen_core::ipc::Decision {
            uptime_secs: self.started.elapsed().as_secs(),
            label,
            temp_c,
            target_rpm: match want {
                Applied::Rpm(rpm) => Some(rpm),
                Applied::Idle => Some(0),
                Applied::Max => Some(self.cfg.fan.max_rpm),
                Applied::Auto | Applied::Unknown => None,
            },
            reason: why.to_owned(),
        });
        while self.history.len() > HISTORY_MAX {
            self.history.pop_front();
        }
    }

    /// Adds this tick's readings to the graph.
    ///
    /// Every tick, including the ones where nothing changed - that is the
    /// difference between this and the decision log, and the reason a graph
    /// drawn from it has the shape the machine actually had.
    fn record_sample(&mut self, temp_c: Option<f32>) {
        let Some(temp_c) = temp_c else {
            // A tick with no temperature is a gap in the record rather than a
            // zero. Drawing it as a reading would put a cliff in the graph
            // where there was only a failed read.
            return;
        };
        self.samples.push_back(omen_core::ipc::Sample {
            uptime_secs: self.started.elapsed().as_secs(),
            temp_c,
            fan_rpm: match self.rpms {
                (Some(a), Some(b)) => Some(a.max(b)),
                (one, two) => one.or(two),
            },
            target_rpm: match self.applied {
                Applied::Rpm(rpm) => Some(rpm),
                Applied::Idle => Some(0),
                Applied::Max => Some(self.cfg.fan.max_rpm),
                _ => None,
            },
            surface_c: self.thermal.surface(),
        });
        while self.samples.len() > SAMPLE_MAX {
            self.samples.pop_front();
        }
    }

    /// Looks for the hwmon again, for when the one we had went away.
    ///
    /// hp-wmi's hwmon is numbered by registration order, so rebuilding and
    /// reloading the module - which this project does every time it is
    /// upgraded - moves it. The cached path then points at nothing, every
    /// write fails, and the old behaviour was to treat that as a cooling
    /// failure and force the fans to full. Looking again first is strictly
    /// better: if it worked, nothing was ever wrong.
    ///
    /// Returns true when a usable fan was found at a NEW path.
    ///
    /// Note that the restore-on-exit guard keeps its own handle, taken at
    /// startup. If the module is reloaded, its path is stale too and the
    /// restore it performs on exit will fail and be logged. That is benign:
    /// the fans are left at the last setpoint, which a module reload has
    /// already reset anyway.
    fn rediscover_fan(&mut self) -> bool {
        let Ok(found) = Fan::discover(self.cfg.fan.min_rpm, self.cfg.fan.max_rpm) else {
            return false;
        };
        let Some(current) = &self.fan else {
            // There was none at startup and now there is: a module loaded
            // after us. Take it.
            warn!("fan control appeared at {}", found.hwmon_path().display());
            self.fan = Some(found);
            self.applied = Applied::Unknown;
            return true;
        };
        if found.hwmon_path() == current.hwmon_path() {
            return false;
        }
        warn!(
            "the fan moved from {} to {} - the module was probably reloaded",
            current.hwmon_path().display(),
            found.hwmon_path().display()
        );
        self.fan = Some(found);
        self.applied = Applied::Unknown;
        true
    }

    /// Compares what the hardware reports with what we last wrote.
    ///
    /// Everything else in this daemon assumes a write that returned Ok stayed
    /// written, and the history of this project says that is optimistic: the
    /// EC has a watchdog on manual control, another tool can write pwm1, and
    /// a suspend or a module reload re-initialises the controller. The
    /// setpoint is re-asserted every ten seconds anyway; this notices when it
    /// had to be, which is the difference between "under control" and
    /// "believed to be under control".
    ///
    /// Two ticks before it counts. One is a race: the read can land between
    /// our write and the firmware applying it.
    fn check_drift(&mut self) {
        // Nothing was written, so there is nothing to have stuck. In
        // read-only mode the daemon keeps a model of what it WOULD have set,
        // and comparing that against hardware someone else is driving
        // reports a disagreement on every tick.
        if self.read_only {
            return;
        }
        let Some(fan) = &self.fan else { return };

        // The mode is the unambiguous half: manual is where we put it, and
        // anything else means the fan is no longer ours - the EC's watchdog
        // took it back, another tool wrote pwm1_enable, or a resume
        // re-initialised the controller.
        let Ok(mode) = fan.mode() else { return };

        let want_rpm = match self.applied {
            Applied::Rpm(rpm) => Some(rpm),
            Applied::Idle => Some(0),
            // Max and Auto are modes rather than setpoints; there is no
            // number to compare in them.
            _ => None,
        };
        let Some(want_rpm) = want_rpm else {
            self.drift_since = None;
            self.drift = None;
            return;
        };

        // Measured, not commanded. This is the correction: `pwm1` on this
        // driver does NOT read back the setpoint that was written to it - it
        // converts the CURRENT fan speed. Measured here, 2026-09-12: at a
        // setpoint of 1800 RPM the fans turned at 1700 and pwm1 read 90
        // (90/255 x 4800 = 1694); a moment later, ramping, 2300 RPM and 122
        // (2296). Comparing what we wrote against that number reports a
        // disagreement on every ramp and most of the steady state, which is
        // what it did: a "the setpoint did not stick" warning every few
        // seconds, and - worse - the setpoint marked unknown and rewritten on
        // every tick, so the status had no target to report.
        //
        // So the question this asks had to change. Not "did the number come
        // back" but "is the fan still ours, and is it turning at something
        // like what we asked for".
        let measured = match self.rpms {
            (Some(a), Some(b)) => Some(a.max(b)),
            (one, two) => one.or(two),
        };
        let Some(measured) = measured else { return };

        let slack = drift_slack(want_rpm, fan.min_rpm());
        let close = measured.abs_diff(want_rpm) <= slack;
        let ours = mode == omen_core::fan::PwmMode::Manual;

        if ours && close {
            if self.drift.is_some() {
                info!("the setpoint is being honoured again");
            }
            self.drift_since = None;
            self.drift = None;
            return;
        }

        // A mode change is immediate; a speed that has not arrived yet is
        // given time to. Fans take several seconds to reach a new setpoint,
        // and a dusty one takes longer, so the window is generous - this is
        // meant to catch a setpoint that never lands, not one that is still
        // on its way.
        let settle = if ours {
            DRIFT_SETTLE
        } else {
            Duration::from_secs(0)
        };

        match self.drift_since {
            None => self.drift_since = Some(Instant::now()),
            Some(since) if since.elapsed() >= settle => {
                let message = if ours {
                    format!(
                        "asked for {want_rpm} RPM, the fans have been at {measured} RPM for {}s",
                        since.elapsed().as_secs()
                    )
                } else {
                    format!("we drive the fan in manual, the hardware reports {mode}")
                };
                let news = self.drift.is_none();
                if news {
                    warn!("the fan setpoint did not stick: {message}");
                }
                self.drift = Some(message);
                // Write it again now: the keep-alive would get there within
                // ten seconds, and there is no reason to wait once we know.
                // Every tick while the fan is not ours; once for a fan that
                // is only slow, which the keep-alive then looks after. It is
                // the same setpoint, so it is not marked unknown - that would
                // put a "new" decision in the log every tick.
                if news || !ours {
                    self.rewrite = true;
                }
            }
            Some(_) => {}
        }
    }

    /// Starts a dust-clearing run.
    ///
    /// Bounded at both ends: a couple of seconds does nothing useful, and a
    /// run long enough to be forgotten about is a laptop screaming on a desk
    /// while its owner is in another room.
    fn start_cleaning(&mut self, seconds: u64) -> u64 {
        let seconds = seconds.clamp(5, 120);
        self.cleaning = Some(Instant::now() + Duration::from_secs(seconds));
        info!("clearing dust for {seconds}s, then back to {}", self.mode);
        seconds
    }

    /// Remembers the zone colours, so they can be put back after a reboot.
    ///
    /// Polled rather than hooked: the colours can be changed by anything with
    /// write access to the LED class - this window, brightnessctl, a script -
    /// and there is no notification for it. Once a minute is often enough for
    /// something that is only read at startup, and the config is only written
    /// when they have actually changed.
    fn remember_zones(
        &mut self,
        lights: Option<&lighting::Lighting>,
        config_path: &std::path::Path,
    ) {
        // A program's colours are not the user's choice for the keyboard.
        // The clock restarts so that the lighting thread has put the real
        // ones back well before they are next looked at.
        if self.wanted_zones().is_some() {
            self.zones_checked = Instant::now();
            return;
        }
        if !self.cfg.lighting.restore_on_start
            || self.cfg.lighting.effect != omen_core::anim::Effect::None
            || self.zones_checked.elapsed() < ZONE_REMEMBER_EVERY
        {
            return;
        }
        self.zones_checked = Instant::now();

        let Some(lights) = lights else { return };
        let Some(zones) = lights.zones() else { return };
        let as_arrays: Vec<[u8; 3]> = zones.iter().map(|c| [c.r, c.g, c.b]).collect();
        // A dark keyboard keeps the level it had before, rather than
        // forgetting it.
        let brightness = lights.brightness().or(self.cfg.lighting.brightness);
        // Dark by choice, not because the battery rule is holding it off.
        let off = lights.is_dark() == Some(true) && self.backlight_wanted() != Some(false);
        if as_arrays == self.cfg.lighting.zones
            && brightness == self.cfg.lighting.brightness
            && off == self.cfg.lighting.backlight_off
        {
            return;
        }

        // Written through a freshly loaded config so a hand edit made since
        // the daemon started is not thrown away by this.
        match Config::load(config_path) {
            Ok(mut on_disk) => {
                on_disk.lighting.zones = as_arrays.clone();
                on_disk.lighting.brightness = brightness;
                on_disk.lighting.backlight_off = off;
                if let Err(e) = on_disk.save(config_path) {
                    debug!("could not remember the keyboard colours: {e}");
                    return;
                }
                self.cfg.lighting.zones = as_arrays;
                self.cfg.lighting.brightness = brightness;
                self.cfg.lighting.backlight_off = off;
                debug!("keyboard colours remembered");
            }
            Err(e) => debug!("could not re-read the configuration to remember colours: {e}"),
        }
    }

    /// Applies the mains/battery rule when the power source changes.
    ///
    /// On the change, not on every tick: a rule that re-applied continuously
    /// could not be overridden, which would make the profile buttons in the
    /// UI stop working while plugged in. And application profiles win - a
    /// game asking for performance is a more specific statement than "this
    /// machine is on battery".
    fn apply_power_rule(&mut self) {
        let Some(ac) = omen_core::power::on_ac() else {
            return;
        };
        self.refresh_adapter(ac);
        self.on_ac = Some(ac);
        // A weak adapter counts as battery for the rule when asked to: the
        // Hub's switch to Eco on a low-wattage adapter.
        let on_ac = ac && !(self.cfg.automation.weak_adapter_is_battery && self.adapter_weak);
        if Some(on_ac) == self.rule_on_ac {
            return;
        }
        // A more specific rule is in force. The change is not taken as dealt
        // with, so this one gets its turn when that ends: a game unplugged
        // half way must not leave the machine in the mains profile.
        if self.active_rule().is_some() {
            return;
        }
        let first = self.rule_on_ac.is_none();
        self.rule_on_ac = Some(on_ac);
        if ac && !on_ac {
            info!("the adapter is too weak for this machine - the battery rule applies");
        }

        let rule = if on_ac {
            self.cfg.automation.on_ac.clone()
        } else {
            self.cfg.automation.on_battery.clone()
        };
        if rule.is_empty() {
            return;
        }
        // At startup the startup_profile has just been applied; letting a
        // power rule immediately overwrite it would make that setting look
        // broken. The rule takes over from the first change onwards.
        if first && self.cfg.automation.startup_profile.is_some() {
            return;
        }
        info!(
            "{} -> {}",
            if on_ac { "on mains" } else { "on battery" },
            rule.summary()
        );

        if let Some(want) = &rule.profile {
            match PlatformProfile::discover() {
                _ if self.read_only => info!("would select the {want} profile (only observing)"),
                Some(pp) if pp.choices().contains(want) => match pp.set(want) {
                    Ok(()) => {
                        self.power_hold = Some((want.clone(), Instant::now()));
                        // Ours: watch_profile would otherwise see a change,
                        // drop the hold just set, and on a hot machine take
                        // it for the firmware's and undo it.
                        self.last_profile = Some(want.clone());
                    }
                    Err(e) => self.problem(format!("could not set the {want} profile: {e}")),
                },
                Some(pp) => warn!("{want:?} is not one of {}", pp.choices().join(" ")),
                None => warn!("no platform_profile to set"),
            }
        }
        if let Some(mode) = rule.fan {
            if mode != self.mode {
                self.mode = mode;
                self.reset_curves();
                self.applied = Applied::Unknown;
            }
        }
        // A power rule with no curve of its own puts the configured one back.
        match (&rule.curve, &self.curve_preset) {
            (Some(name), current) if Some(name) != current.as_ref() => self.use_curve(Some(name)),
            (None, Some(_)) => self.use_curve(None),
            _ => {}
        }
    }

    /// Asks the firmware about the adapter: when the power source changes,
    /// and every half minute on mains - an adapter swapped for another is
    /// not always a change of source. On battery there is none to judge.
    fn refresh_adapter(&mut self, on_ac: bool) {
        const EVERY: Duration = Duration::from_secs(30);
        if !on_ac {
            self.adapter_weak = false;
            self.adapter_checked = None;
            return;
        }
        let changed = self.on_ac != Some(true);
        if changed || self.adapter_checked.is_none_or(|at| at.elapsed() >= EVERY) {
            self.adapter_checked = Some(Instant::now());
            let weak = omen_core::power::adapter_weak();
            if weak != self.adapter_weak {
                info!(
                    "the firmware counts the adapter as {}",
                    if weak {
                        "too weak for this machine"
                    } else {
                        "enough"
                    }
                );
            }
            self.adapter_weak = weak;
        }
    }

    /// Whether the keyboard backlight should be on, given the power source.
    /// `None` when the setting is off and nothing should be done either way.
    fn backlight_wanted(&self) -> Option<bool> {
        self.cfg
            .lighting
            .off_on_battery
            .then(|| self.on_ac.unwrap_or(true))
    }

    /// Selects the configured starting profile, once, at startup.
    ///
    /// Only at startup: doing it on every reload would fight the user every
    /// time the configuration is re-read, and fight the application profiles
    /// every time one of them ends.
    fn apply_startup_profile(&mut self) {
        let Some(want) = self.cfg.automation.startup_profile.clone() else {
            return;
        };
        if self.read_only {
            return;
        }
        match PlatformProfile::discover() {
            Some(pp) if pp.choices().contains(&want) => match pp.set(&want) {
                Ok(()) => info!("startup profile: {want}"),
                Err(e) => self.problem(format!(
                    "could not select the {want} profile at startup: {e}"
                )),
            },
            Some(pp) => warn!(
                "startup_profile {want:?} is not one of {}",
                pp.choices().join(" ")
            ),
            None => warn!("startup_profile is set but there is no platform_profile"),
        }
    }

    /// Keeps the dGPU's power policy where the configuration says.
    ///
    /// Re-asserted rather than set once: udev rules, driver reloads and
    /// resume can all put it back, and a setting that silently stops applying
    /// is worse than one that was never offered.
    fn apply_gpu_power(&mut self) {
        if self.read_only {
            return;
        }
        let want = self.cfg.graphics.dgpu_power;
        let Some(gpu) = self.gpu.get() else {
            return;
        };
        if gpu.control == want.as_str() {
            return;
        }
        match omen_core::gpu::set_power(want) {
            Ok(()) => info!("dGPU runtime power: {} -> {want}", gpu.control),
            Err(e) => self.problem(format!(
                "could not set the dGPU power policy to {want}: {e}"
            )),
        }
        self.gpu.invalidate();
    }

    /// Keeps cTGP and Dynamic Boost in step with the platform profile.
    ///
    /// hp-wmi does this itself on the Victus S boards; on omen_v1_legacy
    /// boards such as 8D24 it only writes the thermal profile, and the GPU's
    /// allowance stays wherever it was. The vendor software sets both with
    /// every profile, so this does too - on the change, whoever made it: the
    /// window, the desktop's power panel or the OMEN key.
    fn apply_gpu_boost(&mut self) {
        if self.read_only || self.cfg.graphics.gpu_boost != omen_core::gpu::Boost::Profile {
            return;
        }
        let Some(profile) = PlatformProfile::discover().and_then(|p| p.get().ok()) else {
            return;
        };
        if self.boost_for.as_deref() == Some(profile.as_str()) {
            return;
        }
        // Nothing to set until the module reports it. Not recorded as done:
        // the module can load after the daemon starts, and then this profile
        // still has to be applied. The check is one sysfs read a tick.
        if omen_core::gpu::boost::read_state().is_none() {
            return;
        }
        let Some((ctgp, ppab)) = omen_core::gpu::boost::for_profile(&profile) else {
            self.boost_for = Some(profile);
            return;
        };
        match omen_core::gpu::boost::set(ctgp, ppab) {
            Ok(()) => info!(
                "{profile}: cTGP {}, Dynamic Boost {}",
                if ctgp { "on" } else { "off" },
                if ppab { "on" } else { "off" }
            ),
            Err(e) => self.problem(format!("could not set the GPU power for {profile}: {e}")),
        }
        // Recorded either way: a write the firmware refuses will be refused
        // again, and a problem a minute is not more informative than one.
        self.boost_for = Some(profile);
    }

    /// Unleashed, PL1, the shared CPU+GPU limit, the battery floor and the
    /// EPP hint - see powerctl. After the GPU boost on purpose: Unleashed's
    /// surface limit may switch Dynamic Boost off, and that must not be
    /// undone in the same tick by the profile putting it back on.
    fn apply_power(&mut self) {
        let profile = PlatformProfile::discover().and_then(|p| p.get().ok());
        let outcome = self.power.tick(powerctl::Ctx {
            cfg: &self.cfg.power,
            profile: profile.as_deref(),
            on_ac: self.on_ac,
            battery: omen_core::power::battery_percent(),
            discharging: omen_core::power::battery_discharging(),
            surface: self.thermal.surface(),
            cpu: self.thermal.hottest_with("cpu/"),
            read_only: self.read_only,
            hold_unleashed: self.rule_holds(omen_core::limits::UNLEASHED)
                && !shared::profile_asked_pending(),
        });
        for what in outcome.problems {
            self.problem(what);
        }
        // Asked every tick because hp-wmi can be loaded again under us; it is
        // one read when nothing has changed.
        if !self.read_only && omen_core::limits::has_unleashed() {
            if let Err(e) = omen_core::limits::set_fn_p_unleashed(true) {
                self.problem(format!("could not let Fn+P reach Unleashed: {e}"));
            }
        }
        if outcome.reapply_boost {
            // The palm-rest limit put back what the GPU had before it, which
            // after a profile change is the old profile's: set this one's
            // again on the next tick.
            self.boost_for = None;
        }
        if outcome.changed_profile {
            // Ours, not the firmware's: watch_profile must not put it back.
            self.last_profile = None;
        }
    }

    /// Logs a hardware command that failed, and keeps it for the UI.
    ///
    /// The same failure again within ten minutes updates the existing entry
    /// instead of adding one: several of these are re-tried every tick, and
    /// a notification per retry would be noise.
    fn problem(&mut self, what: String) {
        warn!("{what}");
        let now = self.started.elapsed().as_secs();
        if let Some(last) = self.problems.iter_mut().rev().find(|p| p.what == what) {
            if now.saturating_sub(last.at_secs) < 600 {
                last.at_secs = now;
                return;
            }
        }
        self.problem_seq += 1;
        self.problems.push_back(omen_core::ipc::Problem {
            id: self.problem_seq,
            at_secs: now,
            what,
        });
        while self.problems.len() > 20 {
            self.problems.pop_front();
        }
    }

    /// Notices the firmware putting the platform profile back.
    ///
    /// Several HP boards silently reset the profile to balanced when the CPU
    /// reaches its PROCHOT threshold, which throws away a performance setting
    /// mid-session with nothing said. Re-applying it blindly would be worse
    /// than the bug: someone who changes the profile in GNOME's power panel
    /// means it, and a daemon that undid that every two seconds would be
    /// unusable.
    ///
    /// So the temperature decides. A profile that changes on its own while
    /// the machine is at the top of its thermal range is the firmware; the
    /// same change on a cool machine is a person, and their choice is adopted
    /// as the new intent without comment.
    fn watch_profile(&mut self, temp_c: Option<f32>) {
        // How close to the critical cutout counts as "hot enough that the
        // firmware might intervene". PROCHOT sits near Tjmax, above our own
        // cutout's neighbourhood.
        const NEAR_PROCHOT_C: f32 = 5.0;
        // How long after that a profile change is still attributed to it.
        const BLAME_WINDOW: Duration = Duration::from_secs(30);

        if let Some(c) = temp_c {
            if c >= self.cfg.safety.critical_c - NEAR_PROCHOT_C {
                self.hot_since = Some(Instant::now());
            }
        }

        // How long after a power rule selects a profile a change nobody asked
        // for is taken for another program restoring its own.
        const HOLD_WINDOW: Duration = Duration::from_secs(90);

        let Some(pp) = PlatformProfile::discover() else {
            return;
        };
        let Ok(now) = pp.get() else { return };

        let Some(before) = self.last_profile.clone() else {
            shared::forget_profile_asked();
            self.last_profile = Some(now);
            return;
        };
        if now == before {
            return;
        }
        // Taken only once the change is seen: the flag is set before the
        // write, so a change asked for through us always finds it here.
        let asked = shared::take_profile_asked();

        // power-profiles-daemon starts after this one and writes the profile
        // it saved at shutdown - often the battery's, the last time the
        // machine was unplugged (seen 2026-10-21: performance on mains at
        // 21:32:24, low-power from PPD at 21:32:33). That is not a choice
        // anyone made now, so the power rule's profile goes back, once. A
        // person changing it through us, or an application or trigger rule,
        // releases the hold.
        if asked || self.active_rule().is_some() || self.game.active().is_some() {
            self.power_hold = None;
        }
        if let Some((want, at)) = self.power_hold.take() {
            if at.elapsed() < HOLD_WINDOW && before == want && now != want && !self.read_only {
                info!(
                    "the profile went {want} -> {now} {}s after the power rule chose it, \
                     without being asked for here - taken for another program restoring \
                     its own; {want} put back",
                    at.elapsed().as_secs()
                );
                match pp.set(&want) {
                    Ok(()) => return,
                    Err(e) => self.problem(format!("could not put the {want} profile back: {e}")),
                }
            }
        }

        let recently_hot = self
            .hot_since
            .is_some_and(|when| when.elapsed() < BLAME_WINDOW);

        // Asked for through us is not the firmware, however hot it is - and
        // somebody choosing a quieter profile on a hot machine least of all.
        if recently_hot && !asked && !self.read_only {
            self.profile_resets += 1;
            warn!(
                "the firmware reset the platform profile {before} -> {now} while the machine \
                 was at the top of its thermal range; putting {before} back"
            );
            match pp.set(&before) {
                Ok(()) => return,
                Err(e) => {
                    self.problem(format!("could not put the {before} profile back: {e}"));
                    // It stands as the new state; there is nothing else to do
                    // and pretending otherwise would make the next tick try
                    // again forever.
                }
            }
        } else {
            debug!("the platform profile changed {before} -> {now}");
        }
        self.last_profile = Some(now);
    }

    /// Keeps the battery's charge limit where the configuration says.
    ///
    /// Re-asserted rather than set once, for the same reason as the dGPU
    /// policy above: a suspend, a driver reload or the firmware's own idea
    /// can put the threshold back, and a limit that quietly stopped applying
    /// is the one failure this setting cannot tolerate - nobody watches a
    /// battery limit, that is the whole point of it.
    fn apply_charge_limit(&mut self) {
        if self.read_only || self.charge_checked.elapsed() < CHARGE_LIMIT_EVERY {
            return;
        }
        self.charge_checked = Instant::now();

        let Some(want) = self.cfg.battery.charge_limit else {
            return;
        };
        let Some(battery) = &self.battery else { return };
        if !battery.supports_limit() {
            // Configured on a machine that cannot do it. Said once per
            // start, not every half minute.
            return;
        }
        if battery.limit() == Some(want) {
            return;
        }
        match battery.set_limit(Some(want)) {
            Ok(()) => info!("battery charge limit -> {want}%"),
            Err(e) => self.problem(format!(
                "could not set the battery charge limit to {want}%: {e}"
            )),
        }
    }

    /// Looks for a configured application, and applies or restores its
    /// profile. The watcher asks for a fan mode; the loop is still the only
    /// thing that sets one.
    fn scan_apps(&mut self) {
        // Also with none configured, while one is in force: deleting the last
        // profile has to end it.
        if (!self.cfg.apps.is_empty() || self.apps.active().is_some())
            && self.apps_scanned.elapsed() >= self.cfg.app_scan_interval()
        {
            self.apps_scanned = Instant::now();
            let matched = appwatch::AppWatch::scan(&self.cfg.apps);
            if matched.is_some() {
                // The less specific rules go first - see Takeover::poll - so
                // that what this one remembers as "before" is the real before.
                let actions = self
                    .game
                    .poll(None, self.mode, self.curve_preset.as_deref());
                self.take_actions(actions);
                self.release_triggers();
            }
            let actions = self
                .apps
                .poll(matched, self.mode, self.curve_preset.as_deref());
            self.take_actions(actions);
        }
        self.scan_gamemode();
    }

    /// Feral GameMode's rule, while GameMode says a game is running.
    ///
    /// Between the application profiles and the triggers: GameMode knows a
    /// game is running but not which, so a profile that names the game is
    /// the more specific statement and wins - and while one holds, this is
    /// released rather than left applied underneath.
    fn scan_gamemode(&mut self) {
        let rule = self.gamemode_rule();
        let holding =
            (self.gamemode && !rule.is_empty() && self.apps.active().is_none()).then(|| {
                (
                    "GameMode".to_owned(),
                    takeover::Want {
                        profile: rule.profile.clone(),
                        fan: rule.fan,
                        curve: rule.curve.clone(),
                    },
                )
            });
        if holding.is_some() {
            self.release_triggers();
        }
        let actions = self
            .game
            .poll(holding, self.mode, self.curve_preset.as_deref());
        self.take_actions(actions);
    }

    fn release_triggers(&mut self) {
        let actions = self
            .triggers
            .release(self.mode, self.curve_preset.as_deref());
        self.take_actions(actions);
    }

    /// GameMode's rule: the configured one, or - when that names nothing -
    /// the Hub's switch to performance for a game.
    ///
    /// The Hub's conditions (`ShouldAutoSwitchToPerformanceMode`): on mains,
    /// with an adapter the firmware counts as enough, and not when the mode
    /// is already performance or Unleashed - a switch "up" to performance
    /// from Unleashed would be a step down. Judged when the game starts;
    /// once the rule holds, only the power source can end it early.
    fn gamemode_rule(&self) -> PowerRule {
        let rule = &self.cfg.automation.gamemode;
        if !rule.is_empty() || !self.cfg.automation.game_performance || !self.gamemode {
            return rule.clone();
        }
        if self.on_ac != Some(true) || self.adapter_weak {
            return PowerRule::default();
        }
        if self.game.active().is_none() {
            let current = PlatformProfile::discover().and_then(|p| p.get().ok());
            if current
                .as_deref()
                .is_some_and(|p| p == "performance" || p == omen_core::limits::UNLEASHED)
            {
                return PowerRule::default();
            }
        }
        PowerRule {
            profile: Some("performance".into()),
            ..PowerRule::default()
        }
    }

    /// Whether the rule in force selected `profile`.
    fn rule_holds(&self, profile: &str) -> bool {
        [
            self.apps.applied_profile(),
            self.game.applied_profile(),
            self.triggers.applied_profile(),
        ]
        .into_iter()
        .flatten()
        .next()
            == Some(profile)
    }

    /// The rule in force, most specific first: an application, GameMode, a
    /// trigger.
    fn active_rule(&self) -> Option<&str> {
        self.apps
            .active()
            .or_else(|| self.game.active())
            .or_else(|| self.triggers.active())
    }

    /// The refresh rate the rules in force ask for, the same precedence as
    /// everything else - and the power source's rule when none does.
    ///
    /// Low-power's own rate comes after a rule that names a rate for the
    /// program running, and before the power source's.
    fn wanted_refresh(&self) -> Option<u32> {
        let eco = self.cfg.automation.eco_refresh_hz.filter(|_| {
            PlatformProfile::discover()
                .and_then(|p| p.get().ok())
                .is_some_and(|p| p == "low-power")
        });
        if let Some(name) = self.apps.active() {
            return self
                .cfg
                .apps
                .iter()
                .find(|a| a.process == name)
                .and_then(|a| a.refresh_hz)
                .or(eco);
        }
        if self.game.active().is_some() {
            if let Some(hz) = self.cfg.automation.gamemode.refresh_hz {
                return Some(hz);
            }
        }
        if eco.is_some() {
            return eco;
        }
        match self.on_ac {
            Some(true) => self.cfg.automation.on_ac.refresh_hz,
            Some(false) => self.cfg.automation.on_battery.refresh_hz,
            None => None,
        }
    }

    /// The keyboard colours the program running asks for.
    fn wanted_zones(&self) -> Option<[omen_core::leds::Rgb; omen_core::leds::ZONE_COUNT]> {
        let name = self.apps.active()?;
        self.cfg
            .apps
            .iter()
            .find(|a| a.process == name)?
            .zone_colours()
    }

    /// Evaluates the state triggers.
    ///
    /// Sampling happens on every tick even when nothing is configured: the
    /// idle counter is a running measurement, and one that only started when
    /// a rule was added would read zero for the first half hour after an edit.
    ///
    /// An application profile outranks every trigger, so while one is in
    /// force the triggers are released rather than merely ignored - leaving
    /// one applied underneath would mean its settings quietly outlive it.
    fn scan_triggers(&mut self, temp_c: Option<f32>) {
        let reading = self.triggers.sample(temp_c, &self.cfg.triggers);
        if self.apps.active().is_some() || self.game.active().is_some() {
            self.release_triggers();
            return;
        }
        let actions = self.triggers.poll(
            &self.cfg.triggers,
            &reading,
            self.mode,
            self.curve_preset.as_deref(),
        );
        self.take_actions(actions);
    }

    /// Applies what a rule asked for. The mode is not written here - setting
    /// `self.mode` is enough, and the loop does the writing.
    fn take_actions(&mut self, actions: takeover::Actions) {
        if actions.wrote_profile {
            // Ours, not the firmware's: watch_profile must not put it back.
            self.last_profile = None;
            self.power_hold = None;
        }
        if let Some(mode) = actions.mode {
            if mode != self.mode {
                self.mode = mode;
                self.reset_curves();
                self.applied = Applied::Unknown;
            }
        }
        if let Some(curve) = actions.curve {
            self.use_curve(curve.as_deref());
        }
    }

    /// Swaps the running curve for a named preset, or puts the configured one
    /// back when given `None`.
    ///
    /// The configuration file is not touched. A game profile that rewrote the
    /// curve someone drew would be a poor trade, and the file is also what
    /// the editor shows.
    fn use_curve(&mut self, preset: Option<&str>) {
        let curve = match preset {
            // The Hub's tables in place of a curve. The governor is left as
            // it is; it drives again when the rule ends.
            Some(name) if name.eq_ignore_ascii_case(omen_core::curve::HUB) => {
                info!("fan -> OMEN Gaming Hub's tables, while the rule holds");
                self.applied = Applied::Unknown;
                // Fresh tables: averages left over from an earlier run would
                // describe a machine that is no longer there.
                self.hub = None;
                self.curve_preset = Some(omen_core::curve::HUB.to_owned());
                return;
            }
            Some(name) => match omen_core::curve::preset(name) {
                Some(curve) => {
                    info!("fan curve -> {name}");
                    curve
                }
                None => {
                    warn!("unknown curve preset {name:?}, leaving the curve alone");
                    return;
                }
            },
            None => match self.cfg.curve() {
                Ok(curve) => {
                    info!("fan curve -> the configured one");
                    curve
                }
                Err(e) => {
                    error!("could not rebuild the configured curve: {e}");
                    return;
                }
            },
        };

        self.governor = Governor::new(
            curve,
            self.cfg.fan.hysteresis_c,
            self.cfg.min_dwell(),
            self.cfg.fan.step_rpm,
        );
        self.applied = Applied::Unknown;
        self.curve_preset = preset.map(str::to_owned);
    }

    fn handle_requests(&mut self, shared: &Shared, config_path: &std::path::Path) {
        if shared.take_reload() {
            match Config::load(config_path) {
                Ok(cfg) => match cfg.curve().and_then(|c| Ok((c, source_governors(&cfg)?))) {
                    Ok((curve, sources)) => {
                        self.source_governors = sources;
                        self.governor = Governor::new(
                            curve,
                            cfg.fan.hysteresis_c,
                            cfg.min_dwell(),
                            cfg.fan.step_rpm,
                        );
                        if cfg.lighting != self.cfg.lighting {
                            self.lighting_changed = true;
                        }
                        let fan = |c: &Config| {
                            (
                                c.fan.algorithm,
                                c.fan.interpolation,
                                c.fan.curve.clone(),
                                c.fan.gpu_curve.clone(),
                                c.fan.surface_curve.clone(),
                            )
                        };
                        let redrawn = fan(&cfg) != fan(&self.cfg);
                        let range = |c: &Config| (c.fan.min_rpm, c.fan.max_rpm);
                        let new_range = range(&cfg) != range(&self.cfg);
                        if cfg.fan.enabled != self.cfg.fan.enabled {
                            warn!(
                                "fan.enabled is now {} - that takes a restart of omend",
                                cfg.fan.enabled
                            );
                        }
                        self.cfg = cfg;
                        if new_range && self.fan.is_some() {
                            match Fan::discover(self.cfg.fan.min_rpm, self.cfg.fan.max_rpm) {
                                Ok(fan) => self.fan = Some(fan),
                                Err(e) => warn!("the new RPM range is not in use yet: {e}"),
                            }
                        }
                        self.applied = Applied::Unknown;
                        self.boost_for = None;
                        self.power.invalidate();
                        self.hub = None;
                        info!("configuration re-read");
                        // A rule's curve holds across a re-read. It is not
                        // in the file, and a resume is a re-read: without
                        // this a game loses its curve to a closed lid. A
                        // curve that was just edited is the newer decision,
                        // though, and drives at once.
                        if redrawn {
                            self.curve_preset = None;
                        } else if let Some(name) = self.curve_preset.clone() {
                            self.use_curve(Some(&name));
                        }
                        self.log_curve();
                    }
                    Err(e) => error!("the new curve is invalid, keeping the old one: {e}"),
                },
                Err(e) => error!("could not read the configuration, keeping the old one: {e}"),
            }
        }

        if let Some(on) = shared.take_gamemode() {
            if on != self.gamemode {
                info!("GameMode {}", if on { "started" } else { "ended" });
            }
            self.gamemode = on;
        }

        if let Some(seconds) = shared.take_clean() {
            self.start_cleaning(seconds);
            self.applied = Applied::Unknown;
        }

        if let Some(mode) = shared.take_request() {
            // Asking for a mode ends a dust run: it is an explicit
            // instruction about the fans, which is what a cleaning run is
            // too, and the newer one wins.
            if self.cleaning.take().is_some() {
                info!("dust clearing cancelled");
            }
            if mode != self.mode {
                info!("mode: {} -> {mode}", self.mode);
                self.mode = mode;
                // Decide from scratch in the new mode.
                self.reset_curves();
                self.applied = Applied::Unknown;
            }
        }
    }

    /// Everything that can override normal driving, in order of severity.
    ///
    /// Returns `true` when normal driving may continue.
    fn guard(&mut self, label: &str, temp: f32) -> bool {
        // Already in an emergency: hold full power until it is properly cool
        // again. Leaving early just re-enters it a few seconds later.
        if let Some(e) = &self.emergency {
            let still_hot = e.recover_below.is_some_and(|limit| temp > limit);
            if Instant::now() < e.hold_until || still_hot {
                debug!("emergency hold ({}), {label} {temp:.1}C", e.reason);
                self.apply(Applied::Max, "emergency");
                return false;
            }
            info!("{label} {temp:.1}C - leaving emergency ({})", e.reason);
            self.emergency = None;
            self.stall_since = None;
            self.applied = Applied::Unknown;
            return true;
        }

        // The critical cutout. Applies in EVERY mode - a manual request from
        // the user does not disable thermal protection.
        if temp >= self.cfg.safety.critical_c {
            // A temperature threshold tripped this, so a temperature drop is
            // the right thing to wait for.
            self.declare_emergency(
                format!(
                    "{label} {temp:.1}C >= critical {:.1}C",
                    self.cfg.safety.critical_c
                ),
                Some(self.cfg.safety.critical_c - self.cfg.safety.recover_delta_c),
                Duration::from_secs(10),
            );
            return false;
        }

        // Cooling failure: hot, and the fans are not turning.
        //
        // This is the check that would have caught the incident. It is
        // deliberately about BEHAVIOUR rather than about a particular mode -
        // whatever the reason the fans are stopped, stopped fans at this
        // temperature are wrong.
        // From this tick's single reading. "Both report zero" is the
        // condition; a tachometer that could not be read at all is not a
        // report of zero, and treating it as one would force full power on
        // every machine whose fan1_input is missing.
        let stopped = matches!(self.rpms, (Some(0), Some(0)));
        if stopped && temp >= self.cfg.safety.stall_temp_c {
            let since = *self.stall_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= self.cfg.stall_grace() {
                // Deliberately NOT waiting for a big temperature drop here.
                // The condition was "fans stopped", and forcing full power
                // ends it immediately - the fans are turning. Under a
                // sustained load the machine never reaches a low temperature,
                // so a temperature-based recovery would pin it at full power
                // for as long as the load lasts. A fixed hold is enough: if
                // the cause is still there, the detector fires again.
                self.declare_emergency(
                    format!(
                        "{label} {temp:.1}C with both fans stopped for {}s",
                        since.elapsed().as_secs()
                    ),
                    None,
                    Duration::from_secs(20),
                );
                // Auto is the mode that produces this on purpose, by handing
                // the fans to an EC that does not take them. Staying in it
                // would oscillate between full power and no cooling, so we
                // take the machine back to the curve and say so.
                if self.mode == ControlMode::Auto {
                    warn!("auto mode is not cooling this machine - switching to the curve");
                    self.mode = ControlMode::Curve;
                    self.reset_curves();
                }
                return false;
            }
            debug!("{label} {temp:.1}C, fans stopped for {:?}", since.elapsed());
        } else {
            self.stall_since = None;
        }

        true
    }

    fn declare_emergency(&mut self, reason: String, recover_below: Option<f32>, hold: Duration) {
        error!("EMERGENCY: {reason} - forcing the fans to full power");
        self.emergency = Some(Emergency {
            reason,
            recover_below,
            hold_until: Instant::now() + hold,
        });
        self.reset_curves();
        self.applied = Applied::Unknown;
        self.apply(Applied::Max, "emergency");
    }

    fn drive(&mut self, label: &str, temp: f32) {
        // A dust run is a user request for full power with an end time. It
        // sits here rather than in guard() on purpose: guard() is for the
        // safety overrides, and a cleaning run must not be able to mask one -
        // if the machine overheats during it, the emergency still takes over
        // and this ends when its timer does.
        //
        // self.mode is not touched by any of it, so a rule or an emergency
        // that changes it meanwhile is what the run ends in.
        if let Some(until) = self.cleaning {
            if Instant::now() < until {
                self.apply(Applied::Max, "clearing dust");
                return;
            }
            info!("dust clearing finished, back to {}", self.mode);
            self.cleaning = None;
            self.reset_curves();
            self.applied = Applied::Unknown;
        }

        match self.mode {
            ControlMode::Curve if self.algorithm() == FanAlgorithm::Hub => {
                self.drive_hub();
            }
            ControlMode::Curve => {
                // Applied on every pass, changed or not: apply() writes only
                // what is new, what the hardware dropped, and the periodic
                // re-assertion - and it can do neither of the last two if a
                // steady temperature never reaches it.
                let (target, why) = self.curve_target(label, temp);
                match target {
                    None => self.apply(Applied::Idle, &why),
                    Some(rpm) => self.apply(Applied::Rpm(rpm), &why),
                }
            }
            ControlMode::Manual { rpm } => self.apply(Applied::Rpm(rpm), "manual"),
            ControlMode::Auto => self.apply(Applied::Auto, "manual"),
            ControlMode::Max => self.apply(Applied::Max, "manual"),
        }
    }

    /// The setpoint the curves ask for, and the reading behind it.
    ///
    /// The main curve on the hottest sensor, as always - unless the GPU has a
    /// curve of its own, when it follows the CPU. Whichever asks for most
    /// wins. A source that cannot be read (a sleeping GPU, most often) has no
    /// say, and the main curve goes back to the hottest reading there is.
    /// A rule's named curve replaces all of them.
    fn curve_target(&mut self, label: &str, temp: f32) -> (omen_core::curve::Target, String) {
        let now = Instant::now();
        let mut main = (label.to_owned(), temp);
        let mut asked = Vec::new();
        if self.curve_preset.is_none() {
            for (source, governor) in &mut self.source_governors {
                let reading = match source {
                    Source::Gpu => self
                        .thermal
                        .hottest_with("dgpu/")
                        .or_else(|| self.thermal.hottest_with("gpu/")),
                    Source::Surface => self.thermal.surface(),
                };
                let Some(c) = reading else {
                    governor.reset();
                    continue;
                };
                if *source == Source::Gpu {
                    if let Some(cpu) = self.thermal.hottest_with("cpu/") {
                        main = ("cpu".to_owned(), cpu);
                    }
                }
                governor.decide(c, now);
                let target = governor.current().flatten();
                asked.push((target, format!("{} {c:.1}C", source.as_str())));
            }
        }
        self.governor.decide(main.1, now);
        let mut best = (
            self.governor.current().flatten(),
            format!("{} {:.1}C", main.0, main.1),
        );
        for other in asked {
            if other.0.unwrap_or(0) > best.0.unwrap_or(0) {
                best = other;
            }
        }
        best
    }

    /// What decides the setpoint now: the configured algorithm, unless a rule
    /// in force asked for the Hub's tables in place of a curve.
    fn algorithm(&self) -> FanAlgorithm {
        if self
            .curve_preset
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(omen_core::curve::HUB))
        {
            FanAlgorithm::Hub
        } else {
            self.cfg.fan.algorithm
        }
    }

    /// OMEN Gaming Hub's tables for the profile in force (hubfan.rs). Each
    /// source is read on its own - the Hub follows whichever asks for most,
    /// rather than the single hottest reading the curve uses.
    fn drive_hub(&mut self) {
        let profile = PlatformProfile::discover().and_then(|p| p.get().ok());
        let set = omen_core::hubfan::for_profile(profile.as_deref());
        if self.hub.as_ref().is_none_or(|h| h.set().name != set.name) {
            info!("fan: OMEN Gaming Hub's {} tables", set.name);
            self.hub = Some(omen_core::hubfan::HubFan::new(set));
        }
        let readings = omen_core::hubfan::Readings {
            cpu: self.thermal.hottest_with("cpu/"),
            gpu: self
                .thermal
                .hottest_with("dgpu/")
                .or_else(|| self.thermal.hottest_with("gpu/")),
            surface: self.thermal.surface(),
        };
        let floor = self.cfg.safety.stall_temp_c;
        let Some(hub) = self.hub.as_mut() else { return };
        let decision = hub.decide(readings, Instant::now(), floor);
        match decision.target {
            None => self.apply(Applied::Idle, &decision.why),
            Some(rpm) => self.apply(Applied::Rpm(rpm), &decision.why),
        }
    }

    fn apply(&mut self, want: Applied, why: &str) {
        // Nothing to write to. Reached only through the emergency paths,
        // which can be entered before the fan is known to be absent.
        let Some(fan) = &self.fan else { return };
        // Held to the range here as well as in the write, so that what is
        // compared below is what is in force. A setpoint outside it would
        // otherwise look new - and be written and logged - on every tick.
        let want = match want {
            Applied::Rpm(rpm) => Applied::Rpm(rpm.clamp(fan.min_rpm(), fan.max_rpm())),
            other => other,
        };
        // Re-assert a setpoint we already hold, from time to time.
        //
        // We are not the only thing that can change it: the EC has a watchdog
        // on manual fan control (Phase 1 3.3, EC 0x63), another tool may write
        // pwm1, and a suspend/resume cycle re-initialises the controller.
        // Whatever the cause, the state it falls back to is the one that is
        // dangerous here - fans stopped, nobody driving - so it is worth one
        // WMI call every ten seconds to know we still mean it. omen-space
        // rewrites its duty on the same interval, for the same reason.
        let repeat = want == self.applied;
        if !repeat {
            self.record(want, why);
        }
        if repeat {
            // Full power too: it is what an emergency relies on. There it is
            // one read, and a write only if the mode is no longer that.
            let refresh = matches!(want, Applied::Rpm(_) | Applied::Idle | Applied::Max)
                && (self.rewrite || self.applied_at.elapsed() >= SETPOINT_KEEPALIVE);
            if !refresh {
                return;
            }
        }
        self.rewrite = false;
        self.applied_at = Instant::now();
        match want {
            Applied::Rpm(rpm) => {
                if repeat {
                    debug!("{why} -> {rpm} RPM (re-asserted)");
                } else {
                    info!(
                        "{why} -> {rpm} RPM (pwm {})",
                        self.fan.as_ref().map(|f| f.rpm_to_pwm(rpm)).unwrap_or(0)
                    );
                }
                if self.read_only {
                    self.applied = want;
                    return;
                }
                let mut result = self.with_fan(|fan| fan.set_target_rpm(rpm));
                if result.is_err() && self.rediscover_fan() {
                    result = self.with_fan(|fan| fan.set_target_rpm(rpm));
                }
                match result {
                    Ok(actual) => {
                        if actual != rpm {
                            debug!("{rpm} RPM requested, clamped to {actual} RPM");
                        }
                        self.applied = Applied::Rpm(actual);
                    }
                    Err(e) => {
                        // A failed write leaves the setpoint in an unknown
                        // state, and the EC will not pick the curve up on its
                        // own. Full power is the state we can be sure about.
                        let reason = format!("could not write the setpoint ({e})");
                        self.declare_emergency(reason, None, Duration::from_secs(20));
                    }
                }
            }
            Applied::Idle => {
                if repeat {
                    debug!("{why} -> fans off (re-asserted)");
                } else {
                    info!("{why} -> fans off (setpoint 0, still ours)");
                }
                if !self.read_only {
                    let mut result = self.with_fan(|fan| fan.set_idle());
                    if result.is_err() && self.rediscover_fan() {
                        result = self.with_fan(|fan| fan.set_idle());
                    }
                    if let Err(e) = result {
                        // Same reasoning as a failed setpoint write: we no
                        // longer know what the fan is doing, and the EC will
                        // not pick it up for us.
                        let reason = format!("could not stop the fans ({e})");
                        self.declare_emergency(reason, None, Duration::from_secs(20));
                        return;
                    }
                }
                self.applied = want;
            }
            Applied::Auto => {
                info!("{why} -> automatic (control with the EC)");
                if !self.read_only {
                    if let Err(e) = self.with_fan(|fan| fan.restore_auto()) {
                        self.problem(format!("could not switch the fans to automatic: {e}"));
                        return;
                    }
                }
                self.applied = want;
            }
            Applied::Max => {
                if !repeat {
                    warn!("{why} -> FANS AT FULL POWER");
                }
                if !self.read_only {
                    let max = |fan: &Fan| fan.set_mode(omen_core::fan::PwmMode::Max);
                    let mut result = self.with_fan(max);
                    if result.is_err() && self.rediscover_fan() {
                        result = self.with_fan(max);
                    }
                    if let Err(e) = result {
                        self.problem(format!("could not switch the fans to full power: {e}"));
                        return;
                    }
                }
                self.applied = want;
            }
            Applied::Unknown => {}
        }
    }

    /// Runs something against the fan, or reports that there is none.
    ///
    /// The error is deliberately the same shape as a failed write, so the
    /// callers do not need a second path: a machine with no fan and a fan
    /// that refused a write are both "the setpoint did not happen".
    fn with_fan<T>(&self, f: impl FnOnce(&Fan) -> omen_core::Result<T>) -> omen_core::Result<T> {
        match &self.fan {
            Some(fan) => f(fan),
            None => Err(omen_core::Error::PwmUnsupported),
        }
    }

    pub fn history(&self, limit: usize) -> Vec<omen_core::ipc::Decision> {
        self.history
            .iter()
            .rev()
            .take(limit)
            .rev()
            .cloned()
            .collect()
    }

    fn take_lighting_change(&mut self) -> Option<omen_core::config::LightingConfig> {
        std::mem::take(&mut self.lighting_changed).then(|| self.cfg.lighting.clone())
    }

    fn snapshot(&self, driver: Option<(String, f32)>) -> Snapshot {
        Snapshot {
            // No fan means no mode: a UI showing "curve" on a machine where
            // nothing is being driven would be a lie in one word.
            mode: self.fan.is_some().then_some(self.mode),
            hw_mode: self
                .fan
                .as_ref()
                .and_then(|f| f.mode().ok())
                .map(|m| m.to_string()),
            driver_label: driver.as_ref().map(|(l, _)| l.clone()),
            driver_temp_c: driver.as_ref().map(|(_, c)| *c),
            target_rpm: match self.applied {
                Applied::Rpm(rpm) => Some(rpm),
                // Zero is a real setpoint we are holding, and saying so is
                // the difference between "quiet" and "nobody is driving".
                Applied::Idle => Some(0),
                _ => None,
            },
            fan1_rpm: self.rpms.0,
            fan2_rpm: self.rpms.1,
            pwm: self.fan.as_ref().and_then(|f| f.pwm().ok()),
            profile: PlatformProfile::discover().and_then(|p| p.get().ok()),
            safety_fallback: self.emergency.is_some(),
            safety_reason: self.emergency.as_ref().map(|e| e.reason.clone()),
            temps: self
                .thermal
                .read_all()
                .into_iter()
                .filter_map(|(l, v)| v.ok().map(|c| (l, c)))
                .collect(),
            curve: Some(CurveSpec {
                points: self.governor.curve().points().to_vec(),
                interpolation: self.governor.curve().interpolation(),
            }),
            gpu_curve: self.cfg.fan.gpu_curve.clone(),
            surface_curve: self.cfg.fan.surface_curve.clone(),
            caps: self.caps.clone(),
            version: Some(omen_core::about::VERSION.to_owned()),
            config_path: self.config_path.to_str().map(str::to_owned),
            cleaning_secs_left: self.cleaning.as_ref().map(|until| {
                until
                    .saturating_duration_since(Instant::now())
                    .as_secs()
                    // Round up, so a run of five seconds does not show four
                    // for most of its life.
                    .max(1)
            }),
            drift: self.drift.clone(),
            on_ac: self.on_ac,
            battery_percent: omen_core::power::battery_percent(),
            charge_limit: self.battery.as_ref().and_then(|b| b.limit()),
            charge_limit_supported: self.battery.as_ref().is_some_and(|b| b.supports_limit()),
            power_ac: self.cfg.automation.on_ac.clone(),
            power_battery: self.cfg.automation.on_battery.clone(),
            curve_preset: self.curve_preset.clone(),
            startup_profile: self.cfg.automation.startup_profile.clone(),
            omen_key: Some(self.cfg.automation.omen_key.to_string()),
            apps: self.cfg.apps.clone(),
            active_app: self.apps.active().map(str::to_owned),
            triggers: self.cfg.triggers.clone(),
            active_trigger: self.triggers.active().map(str::to_owned),
            idle_secs: self.triggers.idle_secs(),
            profile_resets: self.profile_resets,
            lighting_restore: self.cfg.lighting.restore_on_start,
            lighting_off_on_battery: self.cfg.lighting.off_on_battery,
            lighting_fps: self.cfg.lighting.fps,
            effect: Some(self.cfg.lighting.spec()),
            mux: omen_core::gpu::mux::discover(),
            gpu: self.gpu.get(),
            gpu_boost: omen_core::gpu::boost::read_state().map(|(ctgp, ppab)| {
                omen_core::gpu::boost::State {
                    ctgp,
                    ppab,
                    follows_profile: self.cfg.graphics.gpu_boost == omen_core::gpu::Boost::Profile,
                }
            }),
            problems: self.problems.iter().cloned().collect(),
            power: Some(omen_core::ipc::PowerState {
                config: self.cfg.power,
                ranges: Some(omen_core::limits::board().ranges()),
                unleashed_supported: omen_core::limits::has_unleashed(),
                pl1_w: omen_core::limits::pl1(),
                tpp_w: self.power.tpp_now(),
                tpp_base_w: self.power.tpp_base(),
                surface_c: self.thermal.surface(),
                surface_hot: self.power.surface_hot(),
                battery_drain: self.power.battery_drain(),
                epp: omen_core::epp::current(),
                epp_owner: self.power.epp_owner().map(str::to_owned),
            }),
            fan_algorithm: Some(self.algorithm().to_string()),
            hub_tables: (self.algorithm() == FanAlgorithm::Hub)
                .then(|| self.hub.as_ref().map(|h| h.set().name.to_owned()))
                .flatten(),
            cpu_average_c: self.hub.as_ref().and_then(|h| h.cpu_average()),
            gamemode: self.gamemode,
            gamemode_rule: self.cfg.automation.gamemode.clone(),
            game_performance: self.cfg.automation.game_performance,
            weak_adapter_is_battery: self.cfg.automation.weak_adapter_is_battery,
            adapter_weak: self.adapter_weak,
            eco_refresh_hz: self.cfg.automation.eco_refresh_hz,
            refresh_hz: self.wanted_refresh(),
            auto_hands_over: omen_core::fan::auto_hands_over(),
            uptime_secs: self.started.elapsed().as_secs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fan_near_its_setpoint_is_obeying() {
        // Measured on the machine: a setpoint of 1800 RPM turns the fans at
        // 1700. That is the fan doing as it was told, not drift.
        let slack = drift_slack(1800, 1800);
        assert!(1700u32.abs_diff(1800) <= slack);
        // A fan stuck near idle while 1800 was asked for is not.
        assert!(900u32.abs_diff(1800) > slack);
    }

    #[test]
    fn the_slack_grows_with_the_setpoint() {
        assert!(drift_slack(4800, 1800) > drift_slack(1800, 1800));
    }

    #[test]
    fn stopped_fans_are_what_a_setpoint_of_zero_asked_for() {
        // The fans cannot turn below min_rpm, so anything under it is them
        // spinning down - only a fan still running properly means the request
        // did not land.
        let slack = drift_slack(0, 1800);
        assert!(0u32.abs_diff(0) <= slack);
        assert!(1200u32.abs_diff(0) <= slack, "still spinning down");
        assert!(2400u32.abs_diff(0) > slack, "that is not stopping");
    }
}
