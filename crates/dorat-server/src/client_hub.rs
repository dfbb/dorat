use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use dorat_core::protocol::{ClientKind, ServerControl, WireFrame};
use dorat_core::workspace::{TabId, WorkspaceId};

use crate::client_outbound::{
    ClientOutbound, ClientSender, CloseMode, create_client_outbound,
    create_client_outbound_with_limits,
};

/// Client identity ceiling locked by the authenticated transport at registration time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientAuthCeiling {
    /// Local IPC pipe: permits `LocalDesktop` (and any `ClientKind` simulated in tests).
    LocalIpc,
    /// Remote password/Bearer/subprotocol auth: caps at `RemoteDesktop` (downgrades `LocalDesktop`).
    RemoteDesktop,
    /// Remote browser Cookie session auth: forces `Web` regardless of requested `ClientKind`.
    RemoteWebCookie,
}

impl ClientAuthCeiling {
    pub(crate) fn is_local(self) -> bool {
        matches!(self, Self::LocalIpc)
    }

    pub(crate) fn from_is_local(is_local: bool) -> Self {
        if is_local {
            Self::LocalIpc
        } else {
            Self::RemoteDesktop
        }
    }

    pub(crate) fn from_ws_auth_kind(auth_kind: ClientKind) -> Self {
        match auth_kind {
            ClientKind::Web => Self::RemoteWebCookie,
            ClientKind::RemoteDesktop | ClientKind::LocalDesktop => Self::RemoteDesktop,
        }
    }
}

pub(crate) struct HelloOutcome {
    pub is_local: bool,
    pub effective_kind: ClientKind,
    pub sender: ClientSender,
}

pub(crate) struct AttachClientMeta {
    pub sender: ClientSender,
    pub kind: ClientKind,
    pub use_snapshot: bool,
    /// Previous `viewed_tab_id` recorded unconditionally before updating to the new tab,
    /// allowing `handle_attach_tab` to gate throttled foreground CWD sampling on `prev_tab != Some(tab_id)`.
    pub prev_tab: Option<TabId>,
    pub old_focused_tab: Option<TabId>,
    pub is_focused: bool,
}

struct ClientRecord {
    id: u64,
    ceiling: ClientAuthCeiling,
    kind: ClientKind,
    hello_done: bool,
    vt_build_id: Option<String>,
    supports_snapshot: bool,
    supports_compression: bool,
    session_token: Option<String>,
    viewed_workspace_id: Option<WorkspaceId>,
    viewed_tab_id: Option<TabId>,
    focused: bool,
    last_focus_seq: u64,
    sender: ClientSender,
}

pub(crate) struct ClientHub {
    clients: Mutex<HashMap<u64, ClientRecord>>,
    next_client_id: AtomicU64,
    focus_seq: AtomicU64,
}

impl ClientHub {
    pub(crate) fn new() -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
            next_client_id: AtomicU64::new(1),
            focus_seq: AtomicU64::new(1),
        }
    }

    pub(crate) fn register(
        &self,
        ceiling: ClientAuthCeiling,
        session_token: Option<String>,
    ) -> (u64, ClientOutbound) {
        let (sender, outbound) = create_client_outbound();
        let id = self.insert_record(ceiling, session_token, sender);
        (id, outbound)
    }

    pub(crate) fn register_with_limits(
        &self,
        ceiling: ClientAuthCeiling,
        session_token: Option<String>,
        max_frames: usize,
        max_bytes: usize,
    ) -> (u64, ClientOutbound) {
        let (sender, outbound) = create_client_outbound_with_limits(max_frames, max_bytes);
        let id = self.insert_record(ceiling, session_token, sender);
        (id, outbound)
    }

    fn insert_record(
        &self,
        ceiling: ClientAuthCeiling,
        session_token: Option<String>,
        sender: ClientSender,
    ) -> u64 {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let default_kind = if ceiling.is_local() {
            ClientKind::LocalDesktop
        } else {
            ClientKind::Web
        };
        let rec = ClientRecord {
            id,
            ceiling,
            kind: default_kind,
            hello_done: false,
            vt_build_id: None,
            supports_snapshot: false,
            supports_compression: false,
            session_token,
            viewed_workspace_id: None,
            viewed_tab_id: None,
            focused: false,
            last_focus_seq: 0,
            sender,
        };
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, rec);
        id
    }

    pub(crate) fn close_outbound(&self, client_id: u64) {
        if let Some(sender) = self.sender(client_id) {
            sender.close(CloseMode::Immediate);
        }
    }

    pub(crate) fn is_closed(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_none_or(|c| c.sender.is_closed_or_evicted())
    }

    pub(crate) fn disconnect(&self, client_id: u64) -> bool {
        let removed = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&client_id);
        let Some(rec) = removed else {
            return false;
        };
        rec.sender.close(CloseMode::Immediate);
        true
    }

    pub(crate) fn remote_matching_ids(&self, session_token: Option<&str>) -> Vec<u64> {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .values()
            .filter(|c| {
                !c.ceiling.is_local()
                    && session_token.is_none_or(|tok| c.session_token.as_deref() == Some(tok))
            })
            .map(|c| c.id)
            .collect()
    }

    pub(crate) fn notify_remote_shutdown(&self, reason: &str) -> usize {
        let msg = ServerControl::ServerShuttingDown {
            reason: reason.to_string(),
        };
        let Ok(frame) = WireFrame::server_control(&msg) else {
            return 0;
        };
        let remote_senders: Vec<ClientSender> = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            clients
                .values()
                .filter(|c| !c.ceiling.is_local())
                .map(|c| c.sender.clone())
                .collect()
        };
        let mut notified = 0usize;
        for sender in remote_senders {
            if sender.close(CloseMode::Graceful(Some(frame.clone()))) {
                notified += 1;
            }
        }
        notified
    }

    pub(crate) fn remote_client_count(&self) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| !c.ceiling.is_local())
            .count()
    }

    pub(crate) fn hello_counts(&self) -> (usize, usize) {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let mut local = 0usize;
        let mut remote = 0usize;
        for c in clients.values().filter(|c| c.hello_done) {
            if c.ceiling.is_local() {
                local += 1;
            } else {
                remote += 1;
            }
        }
        (local, remote)
    }

    pub(crate) fn complete_hello(
        &self,
        client_id: u64,
        requested_kind: ClientKind,
        vt_build_id: Option<String>,
        supports_snapshot: bool,
        supports_compression: bool,
    ) -> Option<HelloOutcome> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let rec = clients.get_mut(&client_id)?;
        let effective_kind = match rec.ceiling {
            ClientAuthCeiling::LocalIpc => requested_kind,
            ClientAuthCeiling::RemoteDesktop => {
                if requested_kind == ClientKind::LocalDesktop {
                    tracing::warn!(
                        client_id,
                        "remote client attempted to claim LocalDesktop; downgrading to RemoteDesktop"
                    );
                    ClientKind::RemoteDesktop
                } else {
                    requested_kind
                }
            }
            ClientAuthCeiling::RemoteWebCookie => {
                if requested_kind != ClientKind::Web {
                    tracing::warn!(
                        client_id,
                        requested = ?requested_kind,
                        "cookie-authenticated WebSocket client attempted to claim non-Web ClientKind; clamping to Web"
                    );
                }
                ClientKind::Web
            }
        };
        rec.kind = effective_kind;
        rec.hello_done = true;
        rec.vt_build_id = vt_build_id;
        rec.supports_snapshot = supports_snapshot;
        rec.supports_compression = supports_compression;
        Some(HelloOutcome {
            is_local: rec.ceiling.is_local(),
            effective_kind,
            sender: rec.sender.clone(),
        })
    }

    pub(crate) fn is_hello_done(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.hello_done)
    }

    pub(crate) fn is_local(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.ceiling.is_local())
    }

    pub(crate) fn is_desktop(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.hello_done && c.kind.is_desktop())
    }

    pub(crate) fn supports_compression(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.supports_compression)
    }

    pub(crate) fn viewed_tab_id(&self, client_id: u64) -> Option<TabId> {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .and_then(|c| c.viewed_tab_id.clone())
    }

    pub(crate) fn record_attach(
        &self,
        client_id: u64,
        tab_id: &str,
        workspace_id: Option<WorkspaceId>,
        prefer_snapshot: bool,
        host_vt_build_id: &str,
    ) -> Option<AttachClientMeta> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let rec = clients.get_mut(&client_id)?;
        let prev_tab = rec.viewed_tab_id.clone();
        rec.viewed_tab_id = Some(tab_id.to_string());
        rec.viewed_workspace_id = workspace_id;
        let same_build = rec.vt_build_id.as_deref() == Some(host_vt_build_id);
        let use_snapshot = prefer_snapshot && rec.supports_snapshot && same_build;
        let old_focused_tab = if rec.focused && prev_tab.as_deref() != Some(tab_id) {
            prev_tab.clone()
        } else {
            None
        };
        Some(AttachClientMeta {
            sender: rec.sender.clone(),
            kind: rec.kind,
            use_snapshot,
            prev_tab,
            old_focused_tab,
            is_focused: rec.focused,
        })
    }

    pub(crate) fn record_detach(&self, client_id: u64, tab_id: &str) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = clients.get_mut(&client_id)
            && rec.viewed_tab_id.as_deref() == Some(tab_id)
        {
            rec.viewed_tab_id = None;
        }
    }

    pub(crate) fn record_focus(
        &self,
        client_id: u64,
        tab_id: Option<TabId>,
        workspace_id: Option<WorkspaceId>,
        focused: bool,
    ) -> Option<(Option<TabId>, Option<TabId>)> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let rec = clients.get_mut(&client_id)?;
        let prev = rec.viewed_tab_id.clone();
        if let Some(tid) = tab_id {
            rec.viewed_tab_id = Some(tid);
            rec.viewed_workspace_id = workspace_id;
        }
        rec.focused = focused;
        if focused {
            rec.last_focus_seq = self.focus_seq.fetch_add(1, Ordering::Relaxed);
        }
        Some((prev, rec.viewed_tab_id.clone()))
    }

    pub(crate) fn resize_arbitration(
        &self,
        client_id: u64,
        tab_id: &str,
    ) -> Option<(ClientKind, bool)> {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let caller = clients.get(&client_id)?;
        let has_focused_desktop = clients.values().any(|c| {
            c.hello_done
                && c.kind.is_desktop()
                && c.focused
                && c.viewed_tab_id.as_deref() == Some(tab_id)
        });
        Some((caller.kind, has_focused_desktop))
    }

    pub(crate) fn displace_moved_tab_viewers(
        &self,
        tab_id: &str,
        target_workspace_id: &str,
    ) -> Vec<u64> {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let mut displaced = Vec::new();
        for (&cid, rec) in clients.iter_mut() {
            if rec.viewed_tab_id.as_deref() == Some(tab_id)
                && rec.viewed_workspace_id.as_deref() != Some(target_workspace_id)
            {
                rec.viewed_tab_id = None;
                if rec.focused {
                    displaced.push(cid);
                }
            }
        }
        displaced
    }

    pub(crate) fn clear_viewing_tab(&self, tab_id: &str) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for c in clients.values_mut() {
            if c.viewed_tab_id.as_deref() == Some(tab_id) {
                c.viewed_tab_id = None;
            }
        }
    }

    pub(crate) fn clear_viewing_workspace(&self, ws_id: &str, tab_ids: &[TabId]) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for c in clients.values_mut() {
            if c.viewed_workspace_id.as_deref() == Some(ws_id) {
                c.viewed_workspace_id = None;
            }
            if let Some(ref vt) = c.viewed_tab_id
                && tab_ids.iter().any(|tid| tid == vt)
            {
                c.viewed_tab_id = None;
            }
        }
    }

    pub(crate) fn sender(&self, client_id: u64) -> Option<ClientSender> {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .map(|c| c.sender.clone())
    }

    pub(crate) fn send_control_to(&self, client_id: u64, msg: &ServerControl) {
        if let Some(sender) = self.sender(client_id) {
            sender.enqueue_control(msg);
        }
    }

    pub(crate) fn send_osc52_to_focused_tab_viewers(&self, tab_id: &str, text: String) {
        let msg = ServerControl::ClipboardWrite {
            tab_id: tab_id.to_string(),
            text,
        };
        self.send_to_matching(&msg, |c| {
            c.hello_done && c.focused && c.viewed_tab_id.as_deref() == Some(tab_id)
        });
    }

    pub(crate) fn pick_single_notification_target(&self) -> Option<ClientSender> {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .values()
            .filter(|c| c.hello_done && !c.sender.is_closed_or_evicted())
            .max_by_key(|c| (c.focused, c.last_focus_seq, c.ceiling.is_local(), c.id))
            .map(|c| c.sender.clone())
    }

    pub(crate) fn pick_other_local_desktop_gui(&self, caller_id: u64) -> Option<ClientSender> {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .values()
            .filter(|c| {
                c.id != caller_id
                    && c.ceiling.is_local()
                    && c.kind == ClientKind::LocalDesktop
                    && c.hello_done
                    && !c.sender.is_closed_or_evicted()
            })
            .max_by_key(|c| (c.focused, c.last_focus_seq, c.id))
            .map(|c| c.sender.clone())
    }

    pub(crate) fn broadcast_all(&self, msg: &ServerControl) {
        self.send_to_matching(msg, |c| c.hello_done);
    }

    pub(crate) fn broadcast_local_only(&self, msg: &ServerControl) {
        self.send_to_matching(msg, |c| c.hello_done && c.ceiling.is_local());
    }

    pub(crate) fn broadcast_desktop_only(&self, msg: &ServerControl) {
        self.send_to_matching(msg, |c| c.hello_done && c.kind.is_desktop());
    }

    fn send_to_matching(&self, msg: &ServerControl, pred: impl Fn(&ClientRecord) -> bool) {
        let senders: Vec<ClientSender> = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| pred(c))
            .map(|c| c.sender.clone())
            .collect();
        for sender in senders {
            sender.enqueue_control(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_controls(outbound: &mut ClientOutbound) -> Vec<ServerControl> {
        let mut out = Vec::new();
        while let Some(frame) = outbound.try_next_frame() {
            if let Ok(Some(ctrl)) = frame.parse_server_control() {
                out.push(ctrl);
            }
        }
        out
    }

    #[test]
    fn complete_hello_enforces_auth_ceiling_and_counts() {
        let hub = ClientHub::new();
        let (local_id, _local_out) = hub.register(ClientAuthCeiling::LocalIpc, None);
        let (rd_id, _rd_out) = hub.register(ClientAuthCeiling::RemoteDesktop, None);
        let (cookie_id, _cookie_out) =
            hub.register(ClientAuthCeiling::RemoteWebCookie, Some("tok".into()));

        assert_eq!(hub.hello_counts(), (0, 0));
        assert_eq!(hub.remote_client_count(), 2);

        let local = hub
            .complete_hello(local_id, ClientKind::LocalDesktop, Some("vt1".into()), true, true)
            .unwrap();
        assert!(local.is_local);
        assert_eq!(local.effective_kind, ClientKind::LocalDesktop);

        let rd = hub
            .complete_hello(rd_id, ClientKind::LocalDesktop, Some("vt1".into()), true, false)
            .unwrap();
        assert!(!rd.is_local);
        assert_eq!(rd.effective_kind, ClientKind::RemoteDesktop);

        let cookie = hub
            .complete_hello(
                cookie_id,
                ClientKind::RemoteDesktop,
                Some("vt1".into()),
                true,
                false,
            )
            .unwrap();
        assert!(!cookie.is_local);
        assert_eq!(cookie.effective_kind, ClientKind::Web);

        assert_eq!(hub.hello_counts(), (1, 2));
        assert!(hub.is_desktop(local_id));
        assert!(hub.is_desktop(rd_id));
        assert!(!hub.is_desktop(cookie_id));
        assert!(hub.supports_compression(local_id));
        assert!(!hub.supports_compression(rd_id));
    }

    #[test]
    fn record_attach_unconditionally_preserves_prev_tab_and_snapshot_eligibility() {
        let hub = ClientHub::new();
        let (cid, _out) = hub.register(ClientAuthCeiling::RemoteDesktop, None);
        hub.complete_hello(cid, ClientKind::RemoteDesktop, Some("build-a".into()), true, false)
            .unwrap();

        let first = hub
            .record_attach(cid, "t1", Some("ws1".into()), true, "build-a")
            .unwrap();
        assert_eq!(first.prev_tab, None);
        assert_eq!(first.old_focused_tab, None);
        assert!(first.use_snapshot);
        assert!(!first.is_focused);

        // Re-attaching same tab records prev_tab == Some("t1") even when unfocused.
        let same = hub
            .record_attach(cid, "t1", Some("ws1".into()), true, "build-b")
            .unwrap();
        assert_eq!(same.prev_tab.as_deref(), Some("t1"));
        assert_eq!(same.old_focused_tab, None);
        assert!(!same.use_snapshot);

        // Switching tabs while unfocused records prev_tab without old_focused_tab.
        let unfocused_switch = hub
            .record_attach(cid, "t2", Some("ws1".into()), true, "build-a")
            .unwrap();
        assert_eq!(unfocused_switch.prev_tab.as_deref(), Some("t1"));
        assert_eq!(unfocused_switch.old_focused_tab, None);
        assert!(!unfocused_switch.is_focused);

        // Switching tabs while focused populates both prev_tab and old_focused_tab.
        let (prev, cur) = hub
            .record_focus(cid, Some("t2".into()), Some("ws1".into()), true)
            .unwrap();
        assert_eq!(prev.as_deref(), Some("t2"));
        assert_eq!(cur.as_deref(), Some("t2"));
        let focused_switch = hub
            .record_attach(cid, "t3", Some("ws2".into()), true, "build-a")
            .unwrap();
        assert_eq!(focused_switch.prev_tab.as_deref(), Some("t2"));
        assert_eq!(focused_switch.old_focused_tab.as_deref(), Some("t2"));
        assert!(focused_switch.is_focused);
    }

    #[test]
    fn arbitration_osc52_targeting_notifications_and_broadcast_filters() {
        let hub = ClientHub::new();
        let (local_a, mut out_a) = hub.register(ClientAuthCeiling::LocalIpc, None);
        let (local_b, mut out_b) = hub.register(ClientAuthCeiling::LocalIpc, None);
        let (web, mut out_w) = hub.register(ClientAuthCeiling::RemoteWebCookie, Some("tok-1".into()));
        let (pre_hello, mut out_p) = hub.register(ClientAuthCeiling::RemoteDesktop, Some("tok-2".into()));

        hub.complete_hello(local_a, ClientKind::LocalDesktop, None, false, false).unwrap();
        hub.complete_hello(local_b, ClientKind::LocalDesktop, None, false, false).unwrap();
        hub.complete_hello(web, ClientKind::LocalDesktop, None, false, false).unwrap();

        hub.record_attach(local_a, "t1", Some("ws1".into()), false, "v");
        hub.record_focus(local_a, Some("t1".into()), Some("ws1".into()), true);
        hub.record_attach(local_b, "t2", Some("ws1".into()), false, "v");
        hub.record_focus(local_b, Some("t2".into()), Some("ws1".into()), true);
        hub.record_attach(web, "t1", Some("ws1".into()), false, "v");
        hub.record_focus(web, Some("t1".into()), Some("ws1".into()), false);

        // Resize arbitration: web sees focused desktop on t1; t2 sees focused desktop on t2; t3 sees none.
        assert_eq!(hub.resize_arbitration(web, "t1"), Some((ClientKind::Web, true)));
        assert_eq!(hub.resize_arbitration(local_a, "t3"), Some((ClientKind::LocalDesktop, false)));

        // OSC 52 targets only focused viewers of t1 (local_a only).
        hub.send_osc52_to_focused_tab_viewers("t1", "secret".into());
        assert!(matches!(
            drain_controls(&mut out_a).as_slice(),
            [ServerControl::ClipboardWrite { tab_id, text }] if tab_id == "t1" && text == "secret"
        ));
        assert!(drain_controls(&mut out_b).is_empty());
        assert!(drain_controls(&mut out_w).is_empty());

        // Single notification target picks local_b (higher focus_seq); other local GUI from local_b picks local_a.
        let notif = hub.pick_single_notification_target().unwrap();
        notif.enqueue_control(&ServerControl::Pong { nonce: 1 });
        assert_eq!(drain_controls(&mut out_b), vec![ServerControl::Pong { nonce: 1 }]);
        assert!(drain_controls(&mut out_a).is_empty());

        let other = hub.pick_other_local_desktop_gui(local_b).unwrap();
        other.enqueue_control(&ServerControl::Pong { nonce: 2 });
        assert_eq!(drain_controls(&mut out_a), vec![ServerControl::Pong { nonce: 2 }]);

        // Broadcast scopes exclude pre-hello clients.
        hub.broadcast_all(&ServerControl::Pong { nonce: 10 });
        hub.broadcast_local_only(&ServerControl::Pong { nonce: 11 });
        hub.broadcast_desktop_only(&ServerControl::Pong { nonce: 12 });
        assert_eq!(drain_controls(&mut out_a).len(), 3);
        assert_eq!(drain_controls(&mut out_w), vec![ServerControl::Pong { nonce: 10 }]);
        assert!(drain_controls(&mut out_p).is_empty());

        // Moving t1 to ws2 displaces focused viewer local_a (and clears unfocused web without returning it).
        assert_eq!(hub.displace_moved_tab_viewers("t1", "ws2"), vec![local_a]);
        assert_eq!(hub.viewed_tab_id(local_a), None);
        assert_eq!(hub.viewed_tab_id(web), None);

        // Token filtering and graceful shutdown keep remote clients registered until disconnect.
        assert_eq!(hub.remote_matching_ids(Some("tok-1")), vec![web]);
        assert_eq!(hub.remote_matching_ids(None).len(), 2);
        assert_eq!(hub.notify_remote_shutdown("remote_disabled"), 2);
        assert_eq!(hub.remote_client_count(), 2);
        assert!(out_w.is_graceful_shutdown());
        assert!(hub.disconnect(pre_hello));
        assert!(!hub.disconnect(pre_hello));
        assert_eq!(hub.remote_client_count(), 1);
    }
}
