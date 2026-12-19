//! macOS desktop notification delivery & slot-based withdrawal.
//!
//! - When running inside a `.app` bundle (`is_app_bundle() == true`), dynamically loads
//!   `UserNotifications.framework` via `libc::dlopen` (zero link-time dependency for bare CLI
//!   builds) and uses `UNUserNotificationCenter` for in-place slot overwrite, withdrawal
//!   (`removeDeliveredNotificationsWithIdentifiers:` /
//!   `removePendingNotificationRequestsWithIdentifiers:`), and click-to-focus tab routing.
//! - When running as a bare CLI binary (e.g. `cargo test` or `dorat` from a shell), never touches
//!   `UNUserNotificationCenter` (which throws an Objective-C exception without a bundle identifier)
//!   and falls back cleanly to argv-isolated `/usr/bin/osascript`.

use std::cell::Cell;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSBundle, NSDictionary, NSInteger, NSObject, NSObjectProtocol,
    NSString, NSUInteger,
};

/// `UNAuthorizationOptionSound (1 << 1) | UNAuthorizationOptionAlert (1 << 2)`.
const UN_AUTH_OPTIONS_SOUND_ALERT: NSUInteger = 0x06;
/// `UNNotificationPresentationOptionBanner (1 << 4) | List (1 << 3) | Sound (1 << 1)`.
const UN_PRESENTATION_OPTIONS: NSUInteger = 0x1A;

static USER_NOTIFICATIONS_LOADED: OnceLock<bool> = OnceLock::new();

fn ensure_user_notifications_loaded() -> bool {
    *USER_NOTIFICATIONS_LOADED.get_or_init(|| {
        let path = c"/System/Library/Frameworks/UserNotifications.framework/UserNotifications";
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
        !handle.is_null()
    })
}

/// Returns `true` only when the current process is executing from a macOS `.app` bundle with a
/// non-empty `CFBundleIdentifier` and a `.app`-suffixed bundle path.
pub fn is_app_bundle() -> bool {
    let bundle = NSBundle::mainBundle();
    let has_id = bundle
        .bundleIdentifier()
        .is_some_and(|id| !id.to_string().is_empty());
    if !has_id {
        return false;
    }
    bundle
        .bundleURL()
        .path()
        .is_some_and(|path| path.to_string().ends_with(".app"))
}

/// Strips control characters and caps length to 256 scalar values, returning `fallback` if empty.
pub fn sanitize_notification_text(s: &str, fallback: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(256)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_optional_subtitle(subtitle: Option<&str>) -> Option<String> {
    let raw = subtitle?;
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(256)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Constructs strict argv-isolated `/usr/bin/osascript` arguments for bare-CLI fallback delivery.
///
/// User-controlled strings (`title`, `subtitle`, `body`) are NEVER interpolated into the
/// AppleScript source text; they are passed exclusively after `--` as `argv` items.
pub fn build_osascript_args(title: &str, subtitle: Option<&str>, body: &str) -> Vec<String> {
    let safe_title = sanitize_notification_text(title, "dorat");
    let safe_body = sanitize_notification_text(body, "Terminal activity");
    let safe_subtitle = sanitize_optional_subtitle(subtitle);

    if let Some(sub) = safe_subtitle {
        vec![
            "-e".to_string(),
            "on run argv".to_string(),
            "-e".to_string(),
            "display notification (item 2 of argv) with title (item 1 of argv) subtitle (item 3 of argv)"
                .to_string(),
            "-e".to_string(),
            "end run".to_string(),
            "--".to_string(),
            safe_title,
            safe_body,
            sub,
        ]
    } else {
        vec![
            "-e".to_string(),
            "on run argv".to_string(),
            "-e".to_string(),
            "display notification (item 2 of argv) with title (item 1 of argv)".to_string(),
            "-e".to_string(),
            "end run".to_string(),
            "--".to_string(),
            safe_title,
            safe_body,
        ]
    }
}

fn deliver_osascript_notification(title: &str, subtitle: Option<&str>, body: &str) {
    let args = build_osascript_args(title, subtitle, body);
    match Command::new("/usr/bin/osascript")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => {
            tracing::debug!(error = %err, "failed to spawn osascript notification fallback");
        }
    }
}

// ---------------------------------------------------------------------------
// UNUserNotificationCenterDelegate (Dynamic ObjC class for click-to-focus)
// ---------------------------------------------------------------------------

struct NotificationDelegateIvars {
    on_activate: Arc<dyn Fn(String) + Send + Sync>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "DoratNotificationDelegate"]
    #[ivars = NotificationDelegateIvars]
    struct DoratNotificationDelegate;

    unsafe impl NSObjectProtocol for DoratNotificationDelegate {}

    impl DoratNotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present_notification(
            &self,
            _center: &AnyObject,
            _notification: &AnyObject,
            completion_handler: &DynBlock<dyn Fn(NSUInteger)>,
        ) {
            completion_handler.call((UN_PRESENTATION_OPTIONS,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive_notification_response(
            &self,
            _center: &AnyObject,
            response: &AnyObject,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            let tab_id = extract_tab_id_from_response(response);
            if let Some(tab_id) = tab_id
                && !tab_id.is_empty()
            {
                let cb = Arc::clone(&self.ivars().on_activate);
                DispatchQueue::main().exec_async(move || {
                    cb(tab_id);
                });
            }
            completion_handler.call(());
        }
    }
);

impl DoratNotificationDelegate {
    fn new(on_activate: Arc<dyn Fn(String) + Send + Sync>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(NotificationDelegateIvars { on_activate });
        unsafe { msg_send![super(this), init] }
    }
}

fn extract_tab_id_from_response(response: &AnyObject) -> Option<String> {
    unsafe {
        let notification: *mut AnyObject = msg_send![response, notification];
        if notification.is_null() {
            return None;
        }
        let request: *mut AnyObject = msg_send![notification, request];
        if request.is_null() {
            return None;
        }
        let content: *mut AnyObject = msg_send![request, content];
        if content.is_null() {
            return None;
        }
        let user_info: *mut AnyObject = msg_send![content, userInfo];
        if user_info.is_null() {
            return None;
        }
        let key = NSString::from_str("tab_id");
        let val: *mut AnyObject = msg_send![user_info, objectForKey: &*key];
        if val.is_null() {
            return None;
        }
        (&*val).downcast_ref::<NSString>().map(ToString::to_string)
    }
}

fn enqueue_un_request(
    identifier: &str,
    tab_id: &str,
    title: &str,
    subtitle: Option<&str>,
    body: &str,
) {
    let Some(center_cls) = AnyClass::get(c"UNUserNotificationCenter") else {
        return;
    };
    let Some(content_cls) = AnyClass::get(c"UNMutableNotificationContent") else {
        return;
    };
    let Some(request_cls) = AnyClass::get(c"UNNotificationRequest") else {
        return;
    };

    unsafe {
        let center: Option<Retained<AnyObject>> = msg_send![center_cls, currentNotificationCenter];
        let Some(center) = center else {
            return;
        };
        let content: Option<Retained<AnyObject>> = msg_send![content_cls, new];
        let Some(content) = content else {
            return;
        };

        let ns_title = NSString::from_str(title);
        let ns_body = NSString::from_str(body);
        let ns_thread = NSString::from_str(&format!("dorat-tab-{tab_id}"));
        let _: () = msg_send![&*content, setTitle: &*ns_title];
        if let Some(sub) = subtitle {
            let ns_sub = NSString::from_str(sub);
            let _: () = msg_send![&*content, setSubtitle: &*ns_sub];
        }
        let _: () = msg_send![&*content, setBody: &*ns_body];
        let _: () = msg_send![&*content, setThreadIdentifier: &*ns_thread];

        if let Some(sound_cls) = AnyClass::get(c"UNNotificationSound") {
            let default_sound: Option<Retained<AnyObject>> = msg_send![sound_cls, defaultSound];
            if let Some(sound) = default_sound {
                let _: () = msg_send![&*content, setSound: &*sound];
            }
        }

        let k_tab_id = NSString::from_str("tab_id");
        let v_tab_id = NSString::from_str(tab_id);
        let user_info: Retained<NSDictionary<NSString, NSString>> =
            NSDictionary::from_slices(&[&*k_tab_id], &[&*v_tab_id]);
        let _: () = msg_send![&*content, setUserInfo: &*user_info];

        let ns_id = NSString::from_str(identifier);
        let null_trigger: *const AnyObject = std::ptr::null();
        let req: Option<Retained<AnyObject>> = msg_send![
            request_cls,
            requestWithIdentifier: &*ns_id,
            content: &*content,
            trigger: null_trigger
        ];
        let Some(req) = req else {
            return;
        };

        let completion = RcBlock::new(|err: *mut AnyObject| {
            if !err.is_null() {
                tracing::debug!("UNUserNotificationCenter addNotificationRequest reported error");
            }
        });
        let _: () = msg_send![
            &*center,
            addNotificationRequest: &*req,
            withCompletionHandler: &*completion
        ];
    }
}

fn remove_un_identifiers(center: &AnyObject, slot_ids: &[String]) {
    let ns_ids: Vec<Retained<NSString>> = slot_ids
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| NSString::from_str(s))
        .collect();
    if ns_ids.is_empty() {
        return;
    }
    let id_array = NSArray::from_retained_slice(&ns_ids);
    unsafe {
        let _: () = msg_send![center, removeDeliveredNotificationsWithIdentifiers: &*id_array];
        let _: () =
            msg_send![center, removePendingNotificationRequestsWithIdentifiers: &*id_array];
    }
}

// ---------------------------------------------------------------------------
// MacNotificationCenter
// ---------------------------------------------------------------------------

/// macOS notification manager supporting `.app` bundle `UNUserNotificationCenter` delivery,
/// slot-based overwrite/withdrawal, and click-to-focus tab routing, with automatic bare-CLI
/// fallback to argv-isolated `osascript`.
pub struct MacNotificationCenter {
    center: Option<Retained<AnyObject>>,
    _delegate: Option<Retained<DoratNotificationDelegate>>,
    next_misc_seq: Cell<u64>,
}

impl MacNotificationCenter {
    /// Initializes the notification center.
    ///
    /// When `!is_app_bundle()`, skips loading `UserNotifications.framework` entirely so bare CLI
    /// executables and tests never trigger an Objective-C bundle exception.
    pub fn new(on_activate: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        if !is_app_bundle() || !ensure_user_notifications_loaded() {
            return Self {
                center: None,
                _delegate: None,
                next_misc_seq: Cell::new(0),
            };
        }

        let Some(center_cls) = AnyClass::get(c"UNUserNotificationCenter") else {
            return Self {
                center: None,
                _delegate: None,
                next_misc_seq: Cell::new(0),
            };
        };

        let center: Option<Retained<AnyObject>> =
            unsafe { msg_send![center_cls, currentNotificationCenter] };
        let Some(center) = center else {
            return Self {
                center: None,
                _delegate: None,
                next_misc_seq: Cell::new(0),
            };
        };

        let delegate = DoratNotificationDelegate::new(on_activate);
        unsafe {
            let _: () = msg_send![&*center, setDelegate: &*delegate];
        }

        Self {
            center: Some(center),
            _delegate: Some(delegate),
            next_misc_seq: Cell::new(0),
        }
    }

    /// Delivers a desktop notification, overwriting any existing notification sharing `slot_id`.
    pub fn deliver(
        &self,
        mtm: MainThreadMarker,
        tab_id: &str,
        title: &str,
        subtitle: Option<&str>,
        body: &str,
        slot_id: Option<&str>,
    ) {
        let safe_title = sanitize_notification_text(title, "dorat");
        let safe_body = sanitize_notification_text(body, "Terminal activity");
        let safe_subtitle = sanitize_optional_subtitle(subtitle);
        tracing::info!(
            tab_id = %tab_id,
            title = %safe_title,
            subtitle = ?safe_subtitle,
            slot_id = ?slot_id,
            "terminal desktop notification"
        );

        let app = NSApplication::sharedApplication(mtm);
        if !app.isActive() {
            app.requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
        }

        let Some(center) = self.center.as_deref() else {
            deliver_osascript_notification(&safe_title, safe_subtitle.as_deref(), &safe_body);
            return;
        };

        let identifier = match slot_id.filter(|s| !s.is_empty()) {
            Some(slot) => slot.to_string(),
            None => {
                let seq = self.next_misc_seq.get().wrapping_add(1);
                self.next_misc_seq.set(seq);
                format!("dorat-misc-{seq}")
            }
        };
        let tab_id_owned = tab_id.to_string();

        let settings_block = RcBlock::new(move |settings: *mut AnyObject| {
            if settings.is_null() {
                return;
            }
            let status: NSInteger = unsafe { msg_send![settings, authorizationStatus] };
            match status {
                // UNAuthorizationStatusNotDetermined
                0 => {
                    let Some(center_cls) = AnyClass::get(c"UNUserNotificationCenter") else {
                        return;
                    };
                    let center: Option<Retained<AnyObject>> =
                        unsafe { msg_send![center_cls, currentNotificationCenter] };
                    let Some(center) = center else {
                        return;
                    };
                    let id_clone = identifier.clone();
                    let tab_clone = tab_id_owned.clone();
                    let title_clone = safe_title.clone();
                    let sub_clone = safe_subtitle.clone();
                    let body_clone = safe_body.clone();
                    let auth_block = RcBlock::new(move |granted: Bool, _err: *mut AnyObject| {
                        if granted.as_bool() {
                            enqueue_un_request(
                                &id_clone,
                                &tab_clone,
                                &title_clone,
                                sub_clone.as_deref(),
                                &body_clone,
                            );
                        }
                    });
                    unsafe {
                        let _: () = msg_send![
                            &*center,
                            requestAuthorizationWithOptions: UN_AUTH_OPTIONS_SOUND_ALERT,
                            completionHandler: &*auth_block
                        ];
                    }
                }
                // UNAuthorizationStatusAuthorized (2) | UNAuthorizationStatusProvisional (3)
                2 | 3 => {
                    enqueue_un_request(
                        &identifier,
                        &tab_id_owned,
                        &safe_title,
                        safe_subtitle.as_deref(),
                        &safe_body,
                    );
                }
                _ => {}
            }
        });

        unsafe {
            let _: () = msg_send![
                center,
                getNotificationSettingsWithCompletionHandler: &*settings_block
            ];
        }
    }

    /// Withdraws delivered and pending notifications matching `slot_ids`.
    /// No-op in bare CLI fallback mode.
    pub fn withdraw(&self, slot_ids: &[String]) {
        if slot_ids.is_empty() {
            return;
        }
        let Some(center) = self.center.as_deref() else {
            return;
        };
        remove_un_identifiers(center, slot_ids);
    }
}

/// Standalone withdrawal helper safe to call in any process (strict no-op outside `.app` bundles).
pub fn withdraw_notifications(slot_ids: &[String]) {
    if slot_ids.is_empty() || !is_app_bundle() || !ensure_user_notifications_loaded() {
        return;
    }
    let Some(center_cls) = AnyClass::get(c"UNUserNotificationCenter") else {
        return;
    };
    let center: Option<Retained<AnyObject>> =
        unsafe { msg_send![center_cls, currentNotificationCenter] };
    if let Some(center) = center {
        remove_un_identifiers(&center, slot_ids);
    }
}
