//! Windows desktop notification delivery & slot withdrawal (Track 2):
//! - Primary path: WinRT `ToastNotification` with deterministic `<= 16`-char `Tag` and
//!   `Group("dorat")`, plus `ToastNotificationManager::History()?.RemoveGroupedTagWithId(...)`.
//! - Fallback path: Win32 `Shell_NotifyIconW` (`NIF_INFO` balloon) + `FlashWindowEx` when
//!   packaged AppUserModelID / WinRT toast delivery is unavailable.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    SetCurrentProcessExplicitAppUserModelID, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GetForegroundWindow, HICON,
    IDI_APPLICATION, LoadIconW,
};
use windows::core::{HSTRING, PCWSTR};

pub use crate::win_chrome::{
    WINDOWS_APP_USER_MODEL_ID, WINDOWS_TOAST_GROUP, build_toast_xml, escape_toast_xml,
    windows_toast_tag,
};

const TRAY_ICON_UID: u32 = 0xD0A7_0001;

static AUMID_INITIALIZED: OnceLock<()> = OnceLock::new();
static ACTIVE_TRAY_HWNDS: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();

fn tray_hwnd_set() -> &'static Mutex<HashSet<isize>> {
    ACTIVE_TRAY_HWNDS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Registers Dorat's explicit AppUserModelID once per process so WinRT toast notifications
/// and history withdrawals share a consistent application identity on unpackaged desktop runs.
pub fn ensure_app_user_model_id() {
    AUMID_INITIALIZED.get_or_init(|| {
        let wide: Vec<u16> = WINDOWS_APP_USER_MODEL_ID
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(wide.as_ptr()));
        }
    });
}

fn try_deliver_winrt_toast(
    title: &str,
    subtitle: Option<&str>,
    body: &str,
    slot_id: Option<&str>,
) -> windows::core::Result<()> {
    ensure_app_user_model_id();

    let xml = build_toast_xml(title, subtitle, body);
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;

    let toast = ToastNotification::CreateToastNotification(&doc)?;
    if let Some(slot) = slot_id.filter(|s| !s.is_empty()) {
        let tag = windows_toast_tag(slot);
        toast.SetTag(&HSTRING::from(tag))?;
        toast.SetGroup(&HSTRING::from(WINDOWS_TOAST_GROUP))?;
    }

    let app_id = HSTRING::from(WINDOWS_APP_USER_MODEL_ID);
    let notifier = ToastNotificationManager::CreateToastNotifier()
        .or_else(|_| ToastNotificationManager::CreateToastNotifierWithId(&app_id))?;
    notifier.Show(&toast)
}

fn copy_utf16_fixed<const N: usize>(dst: &mut [u16; N], text: &str) {
    dst.fill(0);
    if N <= 1 {
        return;
    }
    let mut idx = 0usize;
    for ch in text.chars() {
        let needed = ch.len_utf16();
        if idx + needed >= N {
            break;
        }
        ch.encode_utf16(&mut dst[idx..idx + needed]);
        idx += needed;
    }
    dst[idx] = 0;
}

fn fallback_tray_icon() -> HICON {
    unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() }
}

fn show_tray_balloon_fallback(hwnd: HWND, title: &str, subtitle: Option<&str>, body: &str) {
    if hwnd.0.is_null() {
        return;
    }

    let combined_body = match subtitle.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) if !body.is_empty() => format!("{sub} — {body}"),
        Some(sub) => sub.to_string(),
        None => body.to_string(),
    };

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_UID,
        uFlags: NIF_ICON | NIF_TIP | NIF_INFO,
        hIcon: fallback_tray_icon(),
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    copy_utf16_fixed(&mut nid.szTip, "Dorat");
    copy_utf16_fixed(&mut nid.szInfoTitle, title);
    copy_utf16_fixed(&mut nid.szInfo, &combined_body);

    let key = hwnd.0 as isize;
    let mut set = tray_hwnd_set().lock().unwrap_or_else(|e| e.into_inner());
    let already_added = set.contains(&key);

    let (first, second) = if already_added {
        (NIM_MODIFY, NIM_ADD)
    } else {
        (NIM_ADD, NIM_MODIFY)
    };
    let ok = unsafe {
        Shell_NotifyIconW(first, &nid).as_bool() || Shell_NotifyIconW(second, &nid).as_bool()
    };
    if ok {
        set.insert(key);
    }
}

fn remove_tray_balloon_fallback(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let key = hwnd.0 as isize;
    let removed = tray_hwnd_set()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    if !removed {
        return;
    }
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_UID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Flashes the taskbar button when a notification arrives while this window is unfocused.
pub fn flash_window_if_unfocused(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        if GetForegroundWindow() == hwnd {
            return;
        }
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: 3,
            dwTimeout: 0,
        };
        let _ = FlashWindowEx(&info);
    }
}

/// Delivers a Windows desktop notification via WinRT `ToastNotification` (with deterministic
/// `Tag` + `Group("dorat")`), falling back gracefully to `Shell_NotifyIconW` (`NIF_INFO`) +
/// `FlashWindowEx` when WinRT toast delivery is unavailable.
pub fn deliver_notification(
    hwnd: HWND,
    title: &str,
    subtitle: Option<&str>,
    body: &str,
    slot_id: Option<&str>,
) {
    if let Err(err) = try_deliver_winrt_toast(title, subtitle, body, slot_id) {
        tracing::debug!(
            error = %err,
            slot_id = ?slot_id,
            "WinRT ToastNotification unavailable; falling back to Shell_NotifyIconW + FlashWindowEx"
        );
        show_tray_balloon_fallback(hwnd, title, subtitle, body);
        flash_window_if_unfocused(hwnd);
    }
}

/// Withdraws previously delivered Windows notifications matching `slot_ids` from WinRT
/// `ToastNotificationManager::History()` and clears any fallback tray balloon for `hwnd`.
pub fn withdraw_notifications(hwnd: HWND, slot_ids: &[String]) {
    if slot_ids.is_empty() {
        return;
    }

    ensure_app_user_model_id();

    if let Ok(history) = ToastNotificationManager::History() {
        let group = HSTRING::from(WINDOWS_TOAST_GROUP);
        let app_id = HSTRING::from(WINDOWS_APP_USER_MODEL_ID);
        for slot_id in slot_ids {
            if slot_id.is_empty() {
                continue;
            }
            let tag = HSTRING::from(windows_toast_tag(slot_id));
            if history
                .RemoveGroupedTagWithId(&tag, &group, &app_id)
                .is_err()
            {
                let _ = history.RemoveGroupedTag(&tag, &group);
            }
        }
    }

    remove_tray_balloon_fallback(hwnd);
}

/// Cleans up any fallback `Shell_NotifyIconW` icon registered for `hwnd` during `WM_DESTROY`.
pub fn cleanup_window_notifications(hwnd: HWND) {
    remove_tray_balloon_fallback(hwnd);
}
