//! macOS power & thermal state monitoring via `NSProcessInfo` and `IOKit.ps`.
//!
//! - `read_system_power_snapshot()` reads `NSProcessInfo::{isLowPowerModeEnabled, thermalState}`
//!   and `IOKit.ps` (`IOPSCopyPowerSourcesInfo` + `IOPSGetProvidingPowerSourceType`), returning
//!   `on_external_power = true` whenever no battery/power-source info is present (desktop Macs,
//!   Mac mini/Studio, VMs).
//! - `MacPowerMonitor` subscribes to `NSProcessInfoPowerStateDidChangeNotification`,
//!   `NSProcessInfoThermalStateDidChangeNotification`, and `IOPSNotificationCreateRunLoopSource`
//!   on `CFRunLoopGetMain()`, always dispatching notifications asynchronously onto the main GCD
//!   queue so callbacks never re-enter `AppState` on background or runloop-source frames.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dispatch2::DispatchQueue;
use dorat_core::power::SystemPowerSnapshot;
use objc2::rc::Retained;
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopSource, CFString, CFType, kCFRunLoopDefaultMode,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol, NSProcessInfo,
    NSProcessInfoPowerStateDidChangeNotification, NSProcessInfoThermalState,
    NSProcessInfoThermalStateDidChangeNotification,
};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> *mut CFType;
    fn IOPSGetProvidingPowerSourceType(snapshot: *const CFType) -> *const CFString;
    fn IOPSNotificationCreateRunLoopSource(
        callback: extern "C" fn(*mut c_void),
        context: *mut c_void,
    ) -> *mut CFRunLoopSource;
}

type PowerChangeCallback = Arc<dyn Fn() + Send + Sync>;

static NEXT_MONITOR_ID: AtomicU64 = AtomicU64::new(1);
static IOPS_CALLBACK: Mutex<Option<(u64, PowerChangeCallback)>> = Mutex::new(None);

extern "C" fn on_iops_power_source_changed(_ctx: *mut c_void) {
    let cb = IOPS_CALLBACK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(_, f)| Arc::clone(f));
    if let Some(cb) = cb {
        DispatchQueue::main().exec_async(move || {
            cb();
        });
    }
}

/// Reads the current macOS AC/battery, Low Power Mode, and thermal pressure snapshot.
///
/// Safe to call on desktop Macs / VMs without batteries and guaranteed to release all
/// CoreFoundation objects owned by `IOPSCopyPowerSourcesInfo`.
pub fn read_system_power_snapshot() -> SystemPowerSnapshot {
    let info = NSProcessInfo::processInfo();
    let low_power_mode = info.isLowPowerModeEnabled();
    let thermal_throttle = matches!(
        info.thermalState(),
        NSProcessInfoThermalState::Serious | NSProcessInfoThermalState::Critical
    );
    let on_external_power = read_iops_on_external_power();
    SystemPowerSnapshot {
        on_external_power,
        low_power_mode,
        thermal_throttle,
    }
}

fn read_iops_on_external_power() -> bool {
    let raw_snapshot = unsafe { IOPSCopyPowerSourcesInfo() };
    let Some(snapshot_nn) = NonNull::new(raw_snapshot) else {
        return true;
    };
    // Own the +1 CFTypeRef so `CFRelease` runs automatically on every exit path.
    let snapshot = unsafe { CFRetained::from_raw(snapshot_nn) };
    let raw_type = unsafe { IOPSGetProvidingPowerSourceType(CFRetained::as_ptr(&snapshot).as_ptr()) };
    if raw_type.is_null() {
        return true;
    }
    let power_source = unsafe { &*raw_type }.to_string();
    power_source != "Battery Power"
}

// ---------------------------------------------------------------------------
// NSNotificationCenter observer (AnyThread)
// ---------------------------------------------------------------------------

struct PowerObserverIvars {
    on_change: Arc<dyn Fn() + Send + Sync>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "DoratPowerObserver"]
    #[ivars = PowerObserverIvars]
    struct DoratPowerObserver;

    unsafe impl NSObjectProtocol for DoratPowerObserver {}

    impl DoratPowerObserver {
        #[unsafe(method(onPowerOrThermalChanged:))]
        fn on_power_or_thermal_changed(&self, _notification: &NSNotification) {
            let cb = Arc::clone(&self.ivars().on_change);
            DispatchQueue::main().exec_async(move || {
                cb();
            });
        }
    }
);

impl DoratPowerObserver {
    fn new(on_change: Arc<dyn Fn() + Send + Sync>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(PowerObserverIvars { on_change });
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// MacPowerMonitor
// ---------------------------------------------------------------------------

/// RAII monitor subscribing to macOS Low Power Mode, thermal pressure, and IOKit power-source
/// change events, unregistering and releasing all observers and runloop sources on `Drop`.
pub struct MacPowerMonitor {
    monitor_id: u64,
    observer: Retained<DoratPowerObserver>,
    iops_source: Option<CFRetained<CFRunLoopSource>>,
}

impl MacPowerMonitor {
    /// Installs `NSNotificationCenter` and `IOKit.ps` runloop observers that invoke `on_change`
    /// asynchronously on the main GCD queue whenever system power or thermal state changes.
    pub fn new(on_change: Arc<dyn Fn() + Send + Sync>) -> Self {
        let monitor_id = NEXT_MONITOR_ID.fetch_add(1, Ordering::Relaxed);
        {
            let mut slot = IOPS_CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some((monitor_id, Arc::clone(&on_change)));
        }

        let observer = DoratPowerObserver::new(on_change);
        let observer_obj: &objc2::runtime::AnyObject = &observer;
        let center = NSNotificationCenter::defaultCenter();
        unsafe {
            center.addObserver_selector_name_object(
                observer_obj,
                sel!(onPowerOrThermalChanged:),
                Some(NSProcessInfoPowerStateDidChangeNotification),
                None,
            );
            center.addObserver_selector_name_object(
                observer_obj,
                sel!(onPowerOrThermalChanged:),
                Some(NSProcessInfoThermalStateDidChangeNotification),
                None,
            );
        }

        let raw_source =
            unsafe { IOPSNotificationCreateRunLoopSource(on_iops_power_source_changed, ptr::null_mut()) };
        let iops_source = NonNull::new(raw_source).map(|nn| unsafe { CFRetained::from_raw(nn) });
        if let Some(ref source) = iops_source
            && let Some(main_rl) = CFRunLoop::main()
        {
            main_rl.add_source(Some(source), unsafe { kCFRunLoopDefaultMode });
        }

        Self {
            monitor_id,
            observer,
            iops_source,
        }
    }
}

impl Drop for MacPowerMonitor {
    fn drop(&mut self) {
        {
            let mut slot = IOPS_CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|(id, _)| *id == self.monitor_id) {
                *slot = None;
            }
        }
        let center = NSNotificationCenter::defaultCenter();
        let observer_obj: &objc2::runtime::AnyObject = &self.observer;
        unsafe {
            center.removeObserver(observer_obj);
        }
        if let Some(ref source) = self.iops_source
            && let Some(main_rl) = CFRunLoop::main()
        {
            main_rl.remove_source(Some(source), unsafe { kCFRunLoopDefaultMode });
        }
    }
}
