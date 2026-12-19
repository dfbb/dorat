use std::time::{Duration, Instant};

use crate::config::PowerSavingMode;

/// Debounce duration for AC/battery power-source transitions to absorb loose cables
/// or brief power flickers without thrashing frame pacing.
pub const POWER_SOURCE_DEBOUNCE: Duration = Duration::from_millis(1_500);

/// Effective power/performance throttling tier applied to rendering and animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PowerTier {
    #[default]
    Full,
    Reduced,
    Saver,
}

/// Concrete frame-pacing and animation targets associated with a [`PowerTier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PowerThrottleTargets {
    /// Multiplier applied to status icon animation step durations (`1` = normal, `2` = half rate).
    pub status_anim_scale: u64,
    /// Timer step interval (ms) for breathing cursor animation.
    pub cursor_breathing_step_ms: u64,
    /// When `true`, `CursorBlinkMode::Breathing` downgrades to classic 600ms blink.
    pub downgrade_breathing_to_blink: bool,
    /// Minimum interval (ms) between continuous rendered frames (`0` = uncapped).
    pub min_frame_interval_ms: u64,
    /// Frame step interval (ms) for discrete wheel smooth-scroll easing.
    pub smooth_scroll_frame_ms: u64,
}

impl PowerTier {
    /// Returns the deterministic throttling targets for this tier.
    pub const fn targets(self) -> PowerThrottleTargets {
        match self {
            Self::Full => PowerThrottleTargets {
                status_anim_scale: 1,
                cursor_breathing_step_ms: 33,
                downgrade_breathing_to_blink: false,
                min_frame_interval_ms: 0,
                smooth_scroll_frame_ms: 16,
            },
            Self::Reduced => PowerThrottleTargets {
                status_anim_scale: 1,
                cursor_breathing_step_ms: 50,
                downgrade_breathing_to_blink: false,
                min_frame_interval_ms: 16,
                smooth_scroll_frame_ms: 16,
            },
            Self::Saver => PowerThrottleTargets {
                status_anim_scale: 2,
                cursor_breathing_step_ms: 600,
                downgrade_breathing_to_blink: true,
                min_frame_interval_ms: 33,
                smooth_scroll_frame_ms: 33,
            },
        }
    }
}

/// Platform-agnostic snapshot of system power and thermal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SystemPowerSnapshot {
    /// `true` when connected to external AC power or when power source is unknown (desktops/VMs);
    /// `false` when running on battery.
    pub on_external_power: bool,
    /// `true` when OS Low Power Mode / Battery Saver is enabled.
    pub low_power_mode: bool,
    /// `true` when the system is under serious or critical thermal pressure.
    pub thermal_throttle: bool,
}

impl Default for SystemPowerSnapshot {
    fn default() -> Self {
        Self {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: false,
        }
    }
}

/// Derives the effective [`PowerTier`] using strictest-wins semantics:
/// - `PowerSavingMode::Off` => always [`PowerTier::Full`]
/// - `PowerSavingMode::Always` => always [`PowerTier::Saver`]
/// - `PowerSavingMode::Auto`:
///   - `low_power_mode || thermal_throttle` => [`PowerTier::Saver`] (even on AC)
///   - `!on_external_power` => [`PowerTier::Reduced`]
///   - otherwise => [`PowerTier::Full`]
pub const fn derive_power_tier(mode: PowerSavingMode, snap: SystemPowerSnapshot) -> PowerTier {
    match mode {
        PowerSavingMode::Off => PowerTier::Full,
        PowerSavingMode::Always => PowerTier::Saver,
        PowerSavingMode::Auto => {
            if snap.low_power_mode || snap.thermal_throttle {
                PowerTier::Saver
            } else if !snap.on_external_power {
                PowerTier::Reduced
            } else {
                PowerTier::Full
            }
        }
    }
}

/// Result returned by [`PowerPolicyState`] transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerPolicyUpdate {
    pub tier: PowerTier,
    pub tier_changed: bool,
    pub debounce_deadline: Option<Instant>,
}

/// Deterministic power policy state machine implementing 1.5s debounce on external-power
/// transitions while applying Low Power Mode, thermal pressure, mode changes, and wake
/// reconciliations immediately.
#[derive(Debug, Clone)]
pub struct PowerPolicyState {
    mode: PowerSavingMode,
    committed: SystemPowerSnapshot,
    tier: PowerTier,
    pending_external_power: Option<(bool, Instant)>,
}

impl PowerPolicyState {
    pub fn new(mode: PowerSavingMode, initial: SystemPowerSnapshot) -> Self {
        let tier = derive_power_tier(mode, initial);
        Self {
            mode,
            committed: initial,
            tier,
            pending_external_power: None,
        }
    }

    pub const fn tier(&self) -> PowerTier {
        self.tier
    }

    pub const fn mode(&self) -> PowerSavingMode {
        self.mode
    }

    pub const fn snapshot(&self) -> SystemPowerSnapshot {
        self.committed
    }

    pub const fn pending_debounce_deadline(&self) -> Option<Instant> {
        match self.pending_external_power {
            Some((_, deadline)) => Some(deadline),
            None => None,
        }
    }

    /// Updates user power-saving mode preference immediately.
    pub fn set_mode(&mut self, mode: PowerSavingMode) -> PowerPolicyUpdate {
        self.mode = mode;
        let next_tier = derive_power_tier(self.mode, self.committed);
        let tier_changed = next_tier != self.tier;
        self.tier = next_tier;
        PowerPolicyUpdate {
            tier: self.tier,
            tier_changed,
            debounce_deadline: self.pending_debounce_deadline(),
        }
    }

    /// Processes a live power snapshot update.
    ///
    /// `low_power_mode` and `thermal_throttle` take effect immediately; `on_external_power`
    /// changes are debounced by [`POWER_SOURCE_DEBOUNCE`] (1.5s), and reverting back to the
    /// committed value within the window cancels the pending transition.
    pub fn update_snapshot(
        &mut self,
        next: SystemPowerSnapshot,
        now: Instant,
    ) -> PowerPolicyUpdate {
        self.committed.low_power_mode = next.low_power_mode;
        self.committed.thermal_throttle = next.thermal_throttle;

        if next.on_external_power == self.committed.on_external_power {
            self.pending_external_power = None;
        } else {
            let keep_existing = matches!(
                self.pending_external_power,
                Some((cand, _)) if cand == next.on_external_power
            );
            if !keep_existing {
                self.pending_external_power =
                    Some((next.on_external_power, now + POWER_SOURCE_DEBOUNCE));
            }
        }

        let next_tier = derive_power_tier(self.mode, self.committed);
        let tier_changed = next_tier != self.tier;
        self.tier = next_tier;
        PowerPolicyUpdate {
            tier: self.tier,
            tier_changed,
            debounce_deadline: self.pending_debounce_deadline(),
        }
    }

    /// Commits a pending debounced `on_external_power` transition if `now >= deadline`.
    pub fn flush_debounce(&mut self, now: Instant) -> PowerPolicyUpdate {
        if let Some((candidate, deadline)) = self.pending_external_power {
            if now >= deadline {
                self.committed.on_external_power = candidate;
                self.pending_external_power = None;
                let next_tier = derive_power_tier(self.mode, self.committed);
                let tier_changed = next_tier != self.tier;
                self.tier = next_tier;
                return PowerPolicyUpdate {
                    tier: self.tier,
                    tier_changed,
                    debounce_deadline: None,
                };
            }
            return PowerPolicyUpdate {
                tier: self.tier,
                tier_changed: false,
                debounce_deadline: Some(deadline),
            };
        }
        PowerPolicyUpdate {
            tier: self.tier,
            tier_changed: false,
            debounce_deadline: None,
        }
    }

    /// Commits all fields of `next` immediately, clearing any pending debounce timer.
    /// Intended for startup initialization, system wake, and window re-activation.
    pub fn apply_immediate(&mut self, next: SystemPowerSnapshot) -> PowerPolicyUpdate {
        self.committed = next;
        self.pending_external_power = None;
        let next_tier = derive_power_tier(self.mode, self.committed);
        let tier_changed = next_tier != self.tier;
        self.tier = next_tier;
        PowerPolicyUpdate {
            tier: self.tier,
            tier_changed,
            debounce_deadline: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_tier_strictest_wins_truth_table() {
        let ac_clean = SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: false,
        };
        let battery_clean = SystemPowerSnapshot {
            on_external_power: false,
            low_power_mode: false,
            thermal_throttle: false,
        };
        let ac_lpm = SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: true,
            thermal_throttle: false,
        };
        let ac_thermal = SystemPowerSnapshot {
            on_external_power: true,
            low_power_mode: false,
            thermal_throttle: true,
        };
        let battery_all = SystemPowerSnapshot {
            on_external_power: false,
            low_power_mode: true,
            thermal_throttle: true,
        };

        assert_eq!(
            derive_power_tier(PowerSavingMode::Auto, ac_clean),
            PowerTier::Full
        );
        assert_eq!(
            derive_power_tier(PowerSavingMode::Auto, battery_clean),
            PowerTier::Reduced
        );
        assert_eq!(
            derive_power_tier(PowerSavingMode::Auto, ac_lpm),
            PowerTier::Saver
        );
        assert_eq!(
            derive_power_tier(PowerSavingMode::Auto, ac_thermal),
            PowerTier::Saver
        );
        assert_eq!(
            derive_power_tier(PowerSavingMode::Auto, battery_all),
            PowerTier::Saver
        );
        assert_eq!(
            derive_power_tier(PowerSavingMode::Off, battery_all),
            PowerTier::Full
        );
        assert_eq!(
            derive_power_tier(PowerSavingMode::Always, ac_clean),
            PowerTier::Saver
        );

        assert_eq!(PowerTier::Full.targets().status_anim_scale, 1);
        assert_eq!(PowerTier::Full.targets().cursor_breathing_step_ms, 33);
        assert!(!PowerTier::Full.targets().downgrade_breathing_to_blink);
        assert_eq!(PowerTier::Full.targets().min_frame_interval_ms, 0);
        assert_eq!(PowerTier::Full.targets().smooth_scroll_frame_ms, 16);

        assert_eq!(PowerTier::Reduced.targets().status_anim_scale, 1);
        assert_eq!(PowerTier::Reduced.targets().cursor_breathing_step_ms, 50);
        assert!(!PowerTier::Reduced.targets().downgrade_breathing_to_blink);
        assert_eq!(PowerTier::Reduced.targets().min_frame_interval_ms, 16);
        assert_eq!(PowerTier::Reduced.targets().smooth_scroll_frame_ms, 16);

        assert_eq!(PowerTier::Saver.targets().status_anim_scale, 2);
        assert_eq!(PowerTier::Saver.targets().cursor_breathing_step_ms, 600);
        assert!(PowerTier::Saver.targets().downgrade_breathing_to_blink);
        assert_eq!(PowerTier::Saver.targets().min_frame_interval_ms, 33);
        assert_eq!(PowerTier::Saver.targets().smooth_scroll_frame_ms, 33);
    }

    #[test]
    fn power_source_debounce_1500ms_and_oscillation_cancel() {
        let t0 = Instant::now();
        let ac = SystemPowerSnapshot::default();
        let battery = SystemPowerSnapshot {
            on_external_power: false,
            low_power_mode: false,
            thermal_throttle: false,
        };

        let mut policy = PowerPolicyState::new(PowerSavingMode::Auto, ac);
        assert_eq!(policy.tier(), PowerTier::Full);
        assert_eq!(policy.pending_debounce_deadline(), None);

        // Unplugging at t0 arms a 1500ms debounce without switching tier immediately.
        let upd = policy.update_snapshot(battery, t0);
        assert_eq!(upd.tier, PowerTier::Full);
        assert!(!upd.tier_changed);
        assert_eq!(upd.debounce_deadline, Some(t0 + POWER_SOURCE_DEBOUNCE));
        assert_eq!(
            policy.pending_debounce_deadline(),
            Some(t0 + POWER_SOURCE_DEBOUNCE)
        );

        // Plugging back in at t0 + 800ms cancels the pending transition cleanly.
        let cancel = policy.update_snapshot(ac, t0 + Duration::from_millis(800));
        assert_eq!(cancel.tier, PowerTier::Full);
        assert!(!cancel.tier_changed);
        assert_eq!(cancel.debounce_deadline, None);
        assert_eq!(policy.pending_debounce_deadline(), None);

        // Unplugging again at t1: still pending at t1 + 1499ms, commits at t1 + 1500ms.
        let t1 = t0 + Duration::from_secs(2);
        let upd2 = policy.update_snapshot(battery, t1);
        assert_eq!(upd2.debounce_deadline, Some(t1 + POWER_SOURCE_DEBOUNCE));

        let early = policy.flush_debounce(t1 + Duration::from_millis(1_499));
        assert_eq!(early.tier, PowerTier::Full);
        assert!(!early.tier_changed);
        assert_eq!(early.debounce_deadline, Some(t1 + POWER_SOURCE_DEBOUNCE));

        let committed = policy.flush_debounce(t1 + POWER_SOURCE_DEBOUNCE);
        assert_eq!(committed.tier, PowerTier::Reduced);
        assert!(committed.tier_changed);
        assert_eq!(committed.debounce_deadline, None);

        // Low power mode and thermal throttle bypass debounce immediately.
        let lpm_now = policy.update_snapshot(
            SystemPowerSnapshot {
                on_external_power: true,
                low_power_mode: true,
                thermal_throttle: false,
            },
            t1 + Duration::from_secs(3),
        );
        assert_eq!(lpm_now.tier, PowerTier::Saver);
        assert!(lpm_now.tier_changed);
        assert!(lpm_now.debounce_deadline.is_some());

        // Immediate wake reconciliation clears pending debounce and commits AC cleanly.
        let wake = policy.apply_immediate(ac);
        assert_eq!(wake.tier, PowerTier::Full);
        assert!(wake.tier_changed);
        assert_eq!(wake.debounce_deadline, None);
    }
}
