//! Windows system power-source monitoring helper (Track 6).
//!
//! Queries Win32 `GetSystemPowerStatus` and delegates conversion to the cross-platform pure
//! function [`snapshot_from_win32_status`] so all AC / battery / Battery Saver / desktop /
//! unknown edge cases are unit-tested on every OS.

use dorat_core::power::SystemPowerSnapshot;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

pub use crate::win_chrome::snapshot_from_win32_status;

/// Reads the current Windows AC / Battery Saver snapshot via `GetSystemPowerStatus`.
///
/// Falls back to [`SystemPowerSnapshot::default`] (`on_external_power = true`,
/// `low_power_mode = false`, `thermal_throttle = false`) if the Win32 call fails so desktops
/// and VMs never spuriously throttle.
pub fn read_system_power_snapshot() -> SystemPowerSnapshot {
    let mut status = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut status) }.is_ok() {
        snapshot_from_win32_status(
            status.ACLineStatus,
            status.SystemStatusFlag,
            status.BatteryFlag,
        )
    } else {
        SystemPowerSnapshot::default()
    }
}
