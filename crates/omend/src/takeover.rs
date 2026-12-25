//! Applying settings while something holds, and putting them back after.
//!
//! Two things need this and they need it identically: an application profile
//! ("while this program is running") and a trigger ("while the machine is in
//! this state"). The mechanics are the interesting part and they are all
//! corner cases, so there is one copy of them here rather than two that drift:
//!
//! * Settings are applied once, when the condition starts. Not every tick -
//!   that would make them un-overridable while it holds, which is not
//!   automation, it is a lock.
//! * What is restored is what was there before, captured at the moment of
//!   takeover. Restoring to a fixed "balanced" would quietly rewrite a choice
//!   the user made an hour ago.
//! * Nothing is restored if the state no longer matches what we applied. If
//!   the user changed things while it held, that is the more recent decision
//!   and it stands.
//!
//! The daemon owns every write to the fan, so this asks rather than writes -
//! the platform profile is the one thing it sets directly, because that is a
//! single sysfs write with no arbitration to do.

use log::{info, warn};

use omen_core::ipc::ControlMode;
use omen_core::profile::PlatformProfile;

/// The three things a rule can ask for. The same set for applications,
/// triggers and power rules, because they are answering the same question
/// about the same machine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Want {
    pub profile: Option<String>,
    pub fan: Option<ControlMode>,
    pub curve: Option<String>,
}

/// What the caller should do about the fan. See the module note: the loop is
/// still the only thing that drives it.
#[derive(Debug, Default)]
pub struct Actions {
    pub mode: Option<ControlMode>,
    /// A named curve to run, or - when a rule ends and we had set one -
    /// `Some(None)` meaning "put the configured curve back".
    pub curve: Option<Option<String>>,
    /// The platform profile was written here, so whatever watches for
    /// somebody else changing it should take the new one as given.
    pub wrote_profile: bool,
}

/// How the logs read. The events are the same, the English is not: a program
/// starts and exits, a condition simply holds or stops holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Voice {
    App,
    Trigger,
}

impl Voice {
    fn engaged(self, name: &str) -> String {
        match self {
            Self::App => format!("{name} is running"),
            Self::Trigger => name.to_owned(),
        }
    }

    fn released(self, name: &str) -> String {
        match self {
            Self::App => format!("{name} exited"),
            Self::Trigger => format!("no longer {name}"),
        }
    }
}

/// What the machine looked like before a rule took over.
#[derive(Debug, Clone)]
struct Previous {
    mode: ControlMode,
    profile: Option<String>,
    /// The named curve in force, when a less specific rule (the power
    /// source's) had set one.
    curve: Option<String>,
}

/// What we changed it to, so we can tell whether anyone has since disagreed.
#[derive(Debug, Clone)]
struct Applied {
    mode: Option<ControlMode>,
    profile: Option<String>,
    curve: Option<String>,
}

#[derive(Debug)]
pub struct Takeover {
    voice: Voice,
    active: Option<(String, Previous, Applied)>,
}

impl Takeover {
    pub fn new(voice: Voice) -> Self {
        Self {
            voice,
            active: None,
        }
    }

    /// The rule in force, by name.
    pub fn active(&self) -> Option<&str> {
        self.active.as_ref().map(|(name, _, _)| name.as_str())
    }

    /// The profile the rule in force selected, if it selected one.
    pub fn applied_profile(&self) -> Option<&str> {
        self.active
            .as_ref()
            .and_then(|(_, _, applied)| applied.profile.as_deref())
    }

    /// One evaluation. `holding` is the rule that should be in force now -
    /// its name and what it wants - or `None` when nothing should be.
    ///
    /// `mode` and `curve` are the daemon's current fan mode and named curve,
    /// which are both what gets remembered as "before" and what tells us
    /// whether our own settings are still in place.
    ///
    /// A less specific rule must be let go of BEFORE a more specific one is
    /// polled: released afterwards, it would find its own setting still in
    /// place whenever the two ask for the same thing, and take it away.
    pub fn poll(
        &mut self,
        holding: Option<(String, Want)>,
        mode: ControlMode,
        curve: Option<&str>,
    ) -> Actions {
        match (self.active.as_ref().map(|(n, _, _)| n.clone()), holding) {
            (None, None) => Actions::default(),

            (None, Some((name, want))) => self.take_over(name, want, mode, curve),

            // The same rule as last time: leave everything alone, so the user
            // can still override it while it holds.
            (Some(current), Some((name, _))) if current == name => Actions::default(),

            // A different rule applies now. Restore first, so what the second
            // one captures as "before" is the real before.
            (Some(_), Some((name, want))) => {
                let restore = self.restore(mode, curve);
                let before = match &restore.curve {
                    Some(back) => back.as_deref(),
                    None => curve,
                };
                let mut actions = self.take_over(name, want, restore.mode.unwrap_or(mode), before);
                if actions.mode.is_none() {
                    actions.mode = restore.mode;
                }
                if actions.curve.is_none() {
                    actions.curve = restore.curve;
                }
                actions.wrote_profile |= restore.wrote_profile;
                actions
            }

            (Some(_), None) => self.restore(mode, curve),
        }
    }

    fn take_over(
        &mut self,
        name: String,
        want: Want,
        mode: ControlMode,
        curve: Option<&str>,
    ) -> Actions {
        let previous = Previous {
            mode,
            profile: PlatformProfile::discover().and_then(|p| p.get().ok()),
            curve: curve.map(str::to_owned),
        };

        let mut applied = Applied {
            mode: want.fan,
            profile: None,
            curve: want.curve.clone(),
        };

        if let Some(target) = &want.profile {
            match PlatformProfile::discover() {
                _ if crate::shared::read_only() => {
                    info!("{name}: would select the {target} profile (only observing)");
                }
                Some(pp) if pp.choices().iter().any(|c| c == target) => match pp.set(target) {
                    Ok(()) => applied.profile = Some(target.clone()),
                    Err(e) => warn!("{name}: could not set profile {target}: {e}"),
                },
                Some(pp) => warn!(
                    "{name}: profile {target:?} is not one of {}",
                    pp.choices().join(" ")
                ),
                None => warn!("{name}: no platform_profile to set"),
            }
        }

        info!(
            "{} -> {} (was {}{})",
            self.voice.engaged(&name),
            summary(&want),
            previous.mode,
            previous
                .profile
                .as_ref()
                .map(|p| format!(", {p}"))
                .unwrap_or_default()
        );

        self.active = Some((name, previous, applied.clone()));
        Actions {
            mode: applied.mode,
            curve: applied.curve.map(Some),
            wrote_profile: applied.profile.is_some(),
        }
    }

    fn restore(&mut self, mode: ControlMode, curve: Option<&str>) -> Actions {
        let Some((name, previous, applied)) = self.active.take() else {
            return Actions::default();
        };

        // The curve first, on its own terms. Nobody can choose a named curve
        // by hand, so one of ours still in force is never somebody's newer
        // decision, whatever happened to the mode or the profile - and left
        // there it would drive the fans until the next reload.
        let curve = applied
            .curve
            .as_deref()
            .filter(|ours| curve.is_some_and(|now| now.eq_ignore_ascii_case(ours)))
            .map(|_| previous.curve.clone());

        // Did anyone disagree with us while it held? If the fan mode is no
        // longer what we set, or the platform profile is not, then the user
        // has made a newer decision and it stands.
        let fan_ours = applied.mode.is_none_or(|m| m == mode);
        let current_profile = PlatformProfile::discover().and_then(|p| p.get().ok());
        let profile_ours = applied
            .profile
            .as_ref()
            .is_none_or(|p| current_profile.as_ref() == Some(p));

        if !fan_ours || !profile_ours {
            info!(
                "{}; leaving the settings alone - they were changed since",
                self.voice.released(&name)
            );
            return Actions {
                curve,
                ..Actions::default()
            };
        }

        let mut wrote_profile = false;
        if applied.profile.is_some() {
            if let (Some(pp), Some(want)) = (PlatformProfile::discover(), &previous.profile) {
                match pp.set(want) {
                    Ok(()) => wrote_profile = true,
                    Err(e) => warn!("could not restore the {want} profile: {e}"),
                }
            }
        }

        info!(
            "{} -> back to {}",
            self.voice.released(&name),
            previous.mode
        );
        Actions {
            mode: applied.mode.map(|_| previous.mode),
            curve,
            wrote_profile,
        }
    }
}

/// What a rule does, in words. The wording is shared with the CLI's own
/// summaries deliberately: a log line and the list in `omenctl app` should
/// describe the same rule the same way.
fn summary(want: &Want) -> String {
    let mut parts = Vec::new();
    if let Some(p) = &want.profile {
        parts.push(p.clone());
    }
    if let Some(c) = &want.curve {
        parts.push(omen_core::curve::rule_curve_label(c));
    } else if let Some(f) = &want.fan {
        parts.push(format!("fan {f}"));
    }
    if parts.is_empty() {
        "nothing to apply".into()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(profile: &str) -> Want {
        Want {
            profile: Some(profile.into()),
            fan: Some(ControlMode::Max),
            curve: None,
        }
    }

    #[test]
    fn taking_over_asks_for_the_fan_mode_and_remembers_the_old_one() {
        let mut t = Takeover::new(Voice::App);
        let actions = t.poll(
            Some(("cs2".into(), want("performance"))),
            ControlMode::Curve,
            None,
        );
        assert_eq!(actions.mode, Some(ControlMode::Max));
        assert_eq!(t.active(), Some("cs2"));

        // Still holding: nothing is re-applied, so a manual change sticks.
        let actions = t.poll(
            Some(("cs2".into(), want("performance"))),
            ControlMode::Max,
            None,
        );
        assert_eq!(actions.mode, None);

        // Released while our setting is still in place -> put the old one back.
        let actions = t.poll(None, ControlMode::Max, None);
        assert_eq!(actions.mode, Some(ControlMode::Curve));
        assert_eq!(t.active(), None);
    }

    #[test]
    fn a_mode_changed_by_hand_is_not_undone() {
        let mut t = Takeover::new(Voice::Trigger);
        t.poll(
            Some(("above 85 C".into(), want("performance"))),
            ControlMode::Curve,
            None,
        );
        // The user asked for something else while it held.
        let actions = t.poll(None, ControlMode::Auto, None);
        assert_eq!(actions.mode, None, "their choice is newer than ours");
    }

    #[test]
    fn a_curve_is_only_put_back_if_we_set_one() {
        let mut t = Takeover::new(Voice::App);
        let no_curve = Want {
            profile: None,
            fan: None,
            curve: None,
        };
        t.poll(Some(("steam".into(), no_curve)), ControlMode::Curve, None);
        assert!(t.poll(None, ControlMode::Curve, None).curve.is_none());

        let with_curve = Want {
            profile: None,
            fan: None,
            curve: Some("quiet".into()),
        };
        let actions = t.poll(Some(("steam".into(), with_curve)), ControlMode::Curve, None);
        assert_eq!(actions.curve, Some(Some("quiet".into())));
        assert_eq!(
            t.poll(None, ControlMode::Curve, Some("quiet")).curve,
            Some(None)
        );
    }

    #[test]
    fn one_rule_replacing_another_restores_before_it_takes_over() {
        let mut t = Takeover::new(Voice::Trigger);
        t.poll(
            Some(("the lid is shut".into(), want("low-power"))),
            ControlMode::Curve,
            None,
        );
        let actions = t.poll(
            Some(("above 85 C".into(), want("performance"))),
            ControlMode::Max,
            None,
        );
        assert_eq!(t.active(), Some("above 85 C"));
        assert_eq!(actions.mode, Some(ControlMode::Max));
    }

    fn curve(name: &str) -> Want {
        Want {
            curve: Some(name.into()),
            ..Want::default()
        }
    }

    #[test]
    fn a_curve_goes_back_to_the_one_the_power_rule_had_set() {
        let mut t = Takeover::new(Voice::App);
        t.poll(
            Some(("cs2".into(), curve("cool"))),
            ControlMode::Curve,
            Some("quiet"),
        );
        let actions = t.poll(None, ControlMode::Curve, Some("cool"));
        assert_eq!(actions.curve, Some(Some("quiet".into())));
    }

    #[test]
    fn a_curve_does_not_outlive_its_rule_when_the_mode_was_changed_by_hand() {
        let mut t = Takeover::new(Voice::App);
        let both = Want {
            fan: Some(ControlMode::Curve),
            ..curve("cool")
        };
        t.poll(Some(("cs2".into(), both)), ControlMode::Curve, None);
        let actions = t.poll(None, ControlMode::Max, Some("cool"));
        assert_eq!(actions.mode, None, "the mode is theirs");
        assert_eq!(actions.curve, Some(None), "the curve was ours");
    }

    #[test]
    fn a_rule_without_a_curve_does_not_keep_the_last_rules() {
        let mut t = Takeover::new(Voice::App);
        t.poll(
            Some(("cs2".into(), curve("cool"))),
            ControlMode::Curve,
            None,
        );
        let actions = t.poll(
            Some(("steam".into(), want("balanced"))),
            ControlMode::Curve,
            Some("cool"),
        );
        assert_eq!(actions.curve, Some(None));
    }

    #[test]
    fn a_curve_edited_since_is_left_alone() {
        let mut t = Takeover::new(Voice::App);
        t.poll(
            Some(("cs2".into(), curve("cool"))),
            ControlMode::Curve,
            None,
        );
        // An edit drops the named curve at once.
        assert_eq!(t.poll(None, ControlMode::Curve, None).curve, None);
    }
}
