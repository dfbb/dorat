//! Single-owner FIFO actor coordinating **Remote Access** lifecycle (ADR 0003).
//!
//! Owns the loopback HTTP listener handle, active **Tunnel**, generation fencing,
//! **Tunnel** state and 40-entry sanitized log ring, **Fixed Access URL** identity,
//! and **Endpoint Announcement** handle with a lock-free `tokio::sync::watch` snapshot.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dorat_core::fixed_url::FixedUrlIdentity;
use dorat_core::protocol::{
    MAX_TUNNEL_LOG_ENTRIES, RemoteTunnelState, TunnelLogEntry, TunnelLogLevel,
};
use dorat_core::security::{AuthGuard, TrustedProxy};
use dorat_tunnel::{QuickTunnelHandle, TunnelEvent, TunnelOrigin, sanitize_log_message};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use crate::announcement::{
    AnnouncementChannels, AnnouncementConfig, AnnouncementTarget, EndpointAnnouncementHandle,
};
use crate::http::RemoteHttpHandle;
use crate::manager::TunnelSpawner;

/// Policy options for [`RemoteAccessCoordinator`].
#[derive(Debug, Clone)]
pub struct RemoteAccessOptions {
    pub enable_remote_http: bool,
    pub enable_tunnel: bool,
    pub shutdown_drain_timeout: Duration,
    pub announcement_config: AnnouncementConfig,
    pub initial_password: String,
}

impl Default for RemoteAccessOptions {
    fn default() -> Self {
        Self {
            enable_remote_http: true,
            enable_tunnel: true,
            shutdown_drain_timeout: Duration::from_millis(250),
            announcement_config: AnnouncementConfig::default(),
            initial_password: String::new(),
        }
    }
}

/// Desired **Remote Access** state derived from local `[remote]` config and server flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAccessSpec {
    pub enabled: bool,
    pub port: u16,
    pub password: String,
}

/// Result of [`RemoteAccessHost::ensure_remote_password`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredPassword {
    pub password: String,
    pub auto_populated: bool,
}

/// Outcome returned by [`RemoteAccessCoordinator::reconcile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    /// Effective validated password when `spec.enabled` was `true`.
    pub effective_password: Option<String>,
    pub password_auto_populated: bool,
    pub listen_addr: Option<String>,
}

/// Error returned by [`RemoteAccessCoordinator::reconcile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAccessError {
    FailClosed(String),
    ShuttingDown,
}

/// Outcome returned by [`RemoteAccessCoordinator::retry_tunnel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryOutcome {
    WokeActiveTunnel,
    NeedsReconcile,
}

/// Tear-free snapshot published through the coordinator's `watch` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAccessSnapshot {
    pub state: RemoteTunnelState,
    pub logs: Vec<TunnelLogEntry>,
    pub listen_addr: Option<String>,
    pub fixed_url_identity: Option<FixedUrlIdentity>,
}

impl Default for RemoteAccessSnapshot {
    fn default() -> Self {
        Self {
            state: RemoteTunnelState::Disabled,
            logs: Vec::new(),
            listen_addr: None,
            fixed_url_identity: None,
        }
    }
}

/// Compact host port implemented by `ServerManager` in production and a fake in tests.
///
/// The coordinator calls every method with no internal locks held.
pub trait RemoteAccessHost: Send + Sync + 'static {
    fn ensure_remote_password(
        &self,
        configured_password: &str,
    ) -> Result<EnsuredPassword, String>;

    fn load_or_create_identity(&self) -> Result<FixedUrlIdentity, String>;

    fn bind_http(
        &self,
        port: u16,
        password: &str,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteHttpHandle, String>> + Send + '_>>;

    fn make_tunnel_origin(
        &self,
        shutdown_rx: watch::Receiver<bool>,
        shutting_down: Arc<AtomicBool>,
    ) -> Arc<dyn TunnelOrigin>;

    fn notify_remote_clients_shutdown(&self, reason: &str) -> usize;

    fn remote_client_count(&self) -> usize;

    fn wait_remote_clients_drain(
        &self,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    fn kick_remote_clients(&self) -> usize;

    fn broadcast_remote_tunnel_status(&self, state: &RemoteTunnelState, logs: &[TunnelLogEntry]);
}

/// External dependencies injected into [`RemoteAccessCoordinator`].
pub struct RemoteAccessPorts {
    pub host: Arc<dyn RemoteAccessHost>,
    pub tunnel_spawner: TunnelSpawner,
    pub announcement_channels: AnnouncementChannels,
}

enum ActorMsg {
    Reconcile {
        spec: RemoteAccessSpec,
        reply: oneshot::Sender<Result<ReconcileOutcome, RemoteAccessError>>,
    },
    RetryTunnel {
        reply: oneshot::Sender<RetryOutcome>,
    },
    TunnelEvent {
        generation: u64,
        event: TunnelEvent,
    },
    AnnouncementLog {
        generation: u64,
        entry: TunnelLogEntry,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Single-owner FIFO actor coordinating **Remote Access** lifecycle.
pub struct RemoteAccessCoordinator {
    cmd_tx: mpsc::UnboundedSender<ActorMsg>,
    snapshot_rx: watch::Receiver<RemoteAccessSnapshot>,
    rtt_slot: Arc<Mutex<Option<QuickTunnelHandle>>>,
    aborted: Arc<AtomicBool>,
    actor_abort: AbortHandle,
}

impl RemoteAccessCoordinator {
    pub fn new(
        auth_guard: Arc<AuthGuard>,
        opts: RemoteAccessOptions,
        ports: RemoteAccessPorts,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(RemoteAccessSnapshot::default());
        let rtt_slot = Arc::new(Mutex::new(None));
        let aborted = Arc::new(AtomicBool::new(false));

        let initial_password = opts.initial_password.clone();
        let actor = Actor {
            auth_guard,
            opts,
            ports,
            cmd_tx: cmd_tx.downgrade(),
            snapshot_tx,
            rtt_slot: Arc::clone(&rtt_slot),
            aborted: Arc::clone(&aborted),
            enabled: false,
            shutting_down: false,
            active_password: initial_password,
            http: None,
            listen_addr: None,
            bound_port: None,
            tunnel_gen: 0,
            tunnel_shutdown_tx: None,
            tunnel_shutting_down: None,
            identity: None,
            announcement: None,
            state: RemoteTunnelState::Disabled,
            logs: VecDeque::with_capacity(MAX_TUNNEL_LOG_ENTRIES),
        };
        let actor_abort = tokio::spawn(actor.run(cmd_rx)).abort_handle();

        Self {
            cmd_tx,
            snapshot_rx,
            rtt_slot,
            aborted,
            actor_abort,
        }
    }

    pub async fn reconcile(
        &self,
        spec: RemoteAccessSpec,
    ) -> Result<ReconcileOutcome, RemoteAccessError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorMsg::Reconcile {
                spec,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(RemoteAccessError::ShuttingDown);
        }
        reply_rx.await.unwrap_or(Err(RemoteAccessError::ShuttingDown))
    }

    pub async fn retry_tunnel(&self) -> RetryOutcome {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorMsg::RetryTunnel { reply: reply_tx })
            .is_err()
        {
            return RetryOutcome::NeedsReconcile;
        }
        reply_rx.await.unwrap_or(RetryOutcome::NeedsReconcile)
    }

    /// Wait-free watch read with live QUIC RTT injected when connected.
    pub fn snapshot(&self) -> RemoteAccessSnapshot {
        let mut snap = self.snapshot_rx.borrow().clone();
        if let RemoteTunnelState::Connected { rtt_ms, .. } = &mut snap.state
            && let Ok(guard) = self.rtt_slot.try_lock()
            && let Some(live) = guard.as_ref().and_then(QuickTunnelHandle::current_rtt_ms)
        {
            *rtt_ms = Some(live);
        }
        snap
    }

    pub fn subscribe(&self) -> watch::Receiver<RemoteAccessSnapshot> {
        self.snapshot_rx.clone()
    }

    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorMsg::Shutdown { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    /// Synchronous immediate abort backing `ServerManager::terminate_without_compaction`.
    pub fn abort_immediately(&self) {
        self.aborted.store(true, Ordering::Release);
        self.actor_abort.abort();
        self.rtt_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

impl Drop for RemoteAccessCoordinator {
    fn drop(&mut self) {
        self.abort_immediately();
    }
}

struct Actor {
    auth_guard: Arc<AuthGuard>,
    opts: RemoteAccessOptions,
    ports: RemoteAccessPorts,
    cmd_tx: mpsc::WeakUnboundedSender<ActorMsg>,
    snapshot_tx: watch::Sender<RemoteAccessSnapshot>,
    rtt_slot: Arc<Mutex<Option<QuickTunnelHandle>>>,
    aborted: Arc<AtomicBool>,
    enabled: bool,
    shutting_down: bool,
    active_password: String,
    http: Option<RemoteHttpHandle>,
    listen_addr: Option<String>,
    bound_port: Option<u16>,
    tunnel_gen: u64,
    tunnel_shutdown_tx: Option<watch::Sender<bool>>,
    tunnel_shutting_down: Option<Arc<AtomicBool>>,
    identity: Option<FixedUrlIdentity>,
    announcement: Option<EndpointAnnouncementHandle>,
    state: RemoteTunnelState,
    logs: VecDeque<TunnelLogEntry>,
}

impl Actor {
    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<ActorMsg>) {
        while let Some(msg) = cmd_rx.recv().await {
            match msg {
                ActorMsg::Reconcile { spec, reply } => {
                    let res = self.handle_reconcile(spec).await;
                    let _ = reply.send(res);
                }
                ActorMsg::RetryTunnel { reply } => {
                    let outcome = self.handle_retry_tunnel();
                    let _ = reply.send(outcome);
                }
                ActorMsg::TunnelEvent { generation, event } => {
                    self.handle_tunnel_event(generation, event);
                }
                ActorMsg::AnnouncementLog { generation, entry } => {
                    if !self.shutting_down
                        && !self.aborted.load(Ordering::Acquire)
                        && generation == self.tunnel_gen
                    {
                        self.push_and_broadcast_log(entry);
                    }
                }
                ActorMsg::Shutdown { reply } => {
                    self.handle_shutdown().await;
                    let _ = reply.send(());
                    break;
                }
            }
        }
    }

    async fn handle_reconcile(
        &mut self,
        spec: RemoteAccessSpec,
    ) -> Result<ReconcileOutcome, RemoteAccessError> {
        if self.shutting_down || self.aborted.load(Ordering::Acquire) {
            return Err(RemoteAccessError::ShuttingDown);
        }

        if !spec.enabled {
            let remote_disabled = self.enabled;
            let password_changed = self.active_password != spec.password;
            if remote_disabled {
                let notified = self
                    .ports
                    .host
                    .notify_remote_clients_shutdown("remote_disabled");
                if notified > 0 || self.ports.host.remote_client_count() > 0 {
                    self.ports
                        .host
                        .wait_remote_clients_drain(self.opts.shutdown_drain_timeout)
                        .await;
                }
                self.auth_guard.update_password("");
                let kicked = self.ports.host.kick_remote_clients();
                tracing::info!(
                    notified,
                    kicked,
                    "remote access disabled; notified remote clients, cleared auth, and stopped remote access"
                );
            } else if password_changed {
                self.auth_guard.update_password(&spec.password);
                let kicked = self.ports.host.kick_remote_clients();
                tracing::info!(
                    kicked,
                    "updated remote auth password and disconnected remote clients"
                );
            }
            self.active_password = spec.password;
            if self.opts.enable_remote_http || remote_disabled {
                self.stop_http();
            }
            self.stop_tunnel().await;
            self.enabled = false;
            self.set_state(RemoteTunnelState::Disabled, true);
            return Ok(ReconcileOutcome {
                effective_password: None,
                password_auto_populated: false,
                listen_addr: None,
            });
        }

        let ensured = match self.ports.host.ensure_remote_password(&spec.password) {
            Ok(ensured) => ensured,
            Err(err_msg) => {
                let clean = self.fail_closed(err_msg).await;
                return Err(RemoteAccessError::FailClosed(clean));
            }
        };

        self.auth_guard
            .update_proxy_policy(TrustedProxy::None, Vec::new());
        let password_changed = self.active_password != ensured.password;
        if password_changed || ensured.auto_populated || !self.auth_guard.has_valid_password() {
            self.auth_guard.update_password(&ensured.password);
            if password_changed || ensured.auto_populated {
                let kicked = self.ports.host.kick_remote_clients();
                tracing::info!(
                    kicked,
                    password_changed,
                    password_auto_populated = ensured.auto_populated,
                    "updated remote auth policy and disconnected remote clients"
                );
            }
        }
        self.active_password = ensured.password.clone();
        self.enabled = true;

        if self.opts.enable_remote_http {
            let need_rebind = self.http.is_none() || self.bound_port != Some(spec.port);
            if need_rebind {
                self.stop_http();
                match self
                    .ports
                    .host
                    .bind_http(spec.port, &ensured.password)
                    .await
                {
                    Ok(handle) => {
                        let addr_str = handle.listen_addr().to_string();
                        self.bound_port = addr_str
                            .parse::<std::net::SocketAddr>()
                            .ok()
                            .map(|sa| sa.port());
                        self.listen_addr = Some(addr_str.clone());
                        self.http = Some(handle);
                        tracing::info!(listen_addr = %addr_str, "remote HTTP/WS listener started");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "remote HTTP/WS listener not started");
                    }
                }
            }
        }

        if self.identity.is_none() {
            match self.ports.host.load_or_create_identity() {
                Ok(id) => {
                    self.identity = Some(id);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to load or create fixed URL identity");
                    self.push_and_broadcast_log(TunnelLogEntry {
                        timestamp_secs: unix_now_secs(),
                        level: TunnelLogLevel::Warn,
                        message: format!("Fixed URL identity error: {err}"),
                    });
                }
            }
        }

        if self.opts.enable_tunnel {
            self.ensure_tunnel_running();
            self.publish_snapshot();
        } else {
            self.set_state(RemoteTunnelState::Disabled, true);
        }

        Ok(ReconcileOutcome {
            effective_password: Some(ensured.password),
            password_auto_populated: ensured.auto_populated,
            listen_addr: self.listen_addr.clone(),
        })
    }

    fn handle_retry_tunnel(&self) -> RetryOutcome {
        if self.shutting_down || self.aborted.load(Ordering::Acquire) {
            return RetryOutcome::NeedsReconcile;
        }
        if let Ok(guard) = self.rtt_slot.lock()
            && let Some(ref handle) = *guard
        {
            handle.trigger_retry();
            return RetryOutcome::WokeActiveTunnel;
        }
        RetryOutcome::NeedsReconcile
    }

    fn handle_tunnel_event(&mut self, generation: u64, event: TunnelEvent) {
        if self.shutting_down
            || self.aborted.load(Ordering::Acquire)
            || generation != self.tunnel_gen
            || self.tunnel_shutdown_tx.is_none()
        {
            return;
        }
        match event {
            TunnelEvent::StateChanged(new_state) => self.set_state(new_state, true),
            TunnelEvent::Log(entry) => self.push_and_broadcast_log(entry),
        }
    }

    async fn handle_shutdown(&mut self) {
        self.shutting_down = true;
        let notified = self
            .ports
            .host
            .notify_remote_clients_shutdown("server_shutdown");
        if notified > 0 || self.ports.host.remote_client_count() > 0 {
            self.ports
                .host
                .wait_remote_clients_drain(self.opts.shutdown_drain_timeout)
                .await;
        }
        self.stop_http();
        self.stop_tunnel().await;
        self.enabled = false;
        self.set_state(RemoteTunnelState::Disabled, false);
    }

    async fn fail_closed(&mut self, err_msg: String) -> String {
        let clean_msg = sanitize_log_message(&err_msg);
        self.auth_guard.update_password("");
        let kicked = self.ports.host.kick_remote_clients();
        self.stop_http();
        self.stop_tunnel().await;
        self.enabled = false;
        self.active_password.clear();

        let new_state = RemoteTunnelState::Error {
            message: clean_msg.clone(),
            retry_in_secs: None,
        };
        self.state = new_state.clone();
        push_tunnel_log_entry(
            &mut self.logs,
            TunnelLogEntry {
                timestamp_secs: unix_now_secs(),
                level: TunnelLogLevel::Error,
                message: clean_msg.clone(),
            },
        );
        let logs: Vec<TunnelLogEntry> = self.logs.iter().cloned().collect();
        self.publish_snapshot();
        tracing::warn!(
            kicked,
            error = %clean_msg,
            "remote services failed closed due to invalid or unpersisted password"
        );
        self.ports
            .host
            .broadcast_remote_tunnel_status(&new_state, &logs);
        clean_msg
    }

    fn stop_http(&mut self) {
        if let Some(old) = self.http.take() {
            old.mark_shutting_down();
            old.shutdown();
        }
        self.listen_addr = None;
        self.bound_port = None;
    }

    fn ensure_tunnel_running(&mut self) {
        if !self.opts.enable_tunnel
            || self.shutting_down
            || self.aborted.load(Ordering::Acquire)
            || self.tunnel_shutdown_tx.is_some()
        {
            return;
        }
        self.tunnel_gen = self.tunnel_gen.saturating_add(1);
        let tunnel_gen = self.tunnel_gen;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let origin = self
            .ports
            .host
            .make_tunnel_origin(shutdown_rx, Arc::clone(&shutting_down));
        let cmd_tx = self.cmd_tx.clone();
        let on_event: Arc<dyn Fn(TunnelEvent) + Send + Sync> = Arc::new(move |event| {
            if let Some(tx) = cmd_tx.upgrade() {
                let _ = tx.send(ActorMsg::TunnelEvent {
                    generation: tunnel_gen,
                    event,
                });
            }
        });

        let handle = (self.ports.tunnel_spawner)(origin, on_event);
        *self.rtt_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        self.tunnel_shutdown_tx = Some(shutdown_tx);
        self.tunnel_shutting_down = Some(shutting_down);
    }

    async fn stop_tunnel(&mut self) {
        self.stop_announcement();
        self.tunnel_gen = self.tunnel_gen.saturating_add(1);
        if let Some(flag) = self.tunnel_shutting_down.take() {
            flag.store(true, Ordering::Release);
        }
        if let Some(tx) = self.tunnel_shutdown_tx.take() {
            let _ = tx.send(true);
        }
        let handle = self
            .rtt_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.shutdown().await;
        }
    }

    fn stop_announcement(&mut self) {
        if let Some(mut handle) = self.announcement.take() {
            handle.stop();
        }
    }

    fn set_state(&mut self, new_state: RemoteTunnelState, broadcast: bool) {
        if self.state == new_state {
            self.publish_snapshot();
            return;
        }
        self.state = new_state.clone();
        self.sync_announcement_for_state(&new_state);
        self.publish_snapshot();
        if broadcast {
            let logs: Vec<TunnelLogEntry> = self.logs.iter().cloned().collect();
            self.ports
                .host
                .broadcast_remote_tunnel_status(&new_state, &logs);
        }
    }

    fn sync_announcement_for_state(&mut self, state: &RemoteTunnelState) {
        if self.shutting_down || self.aborted.load(Ordering::Acquire) {
            self.stop_announcement();
            return;
        }
        match state {
            RemoteTunnelState::Connected {
                provider,
                public_url,
                ..
            } => {
                if self.tunnel_shutdown_tx.is_none() {
                    self.stop_announcement();
                    return;
                }
                let target = AnnouncementTarget {
                    public_url: public_url.clone(),
                    provider: provider
                        .map(|p| p.display_name())
                        .unwrap_or("unknown")
                        .to_string(),
                };
                if let Some(ref handle) = self.announcement {
                    handle.update_target(Some(target));
                    return;
                }
                let identity = match self.identity.clone() {
                    Some(id) => id,
                    None => match self.ports.host.load_or_create_identity() {
                        Ok(id) => {
                            self.identity = Some(id.clone());
                            id
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "cannot start endpoint announcement: fixed URL identity unavailable");
                            self.push_and_broadcast_log(TunnelLogEntry {
                                timestamp_secs: unix_now_secs(),
                                level: TunnelLogLevel::Warn,
                                message: format!("Fixed URL identity error: {err}"),
                            });
                            return;
                        }
                    },
                };
                let cmd_tx = self.cmd_tx.clone();
                let generation = self.tunnel_gen;
                let on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync> = Arc::new(move |entry| {
                    if let Some(tx) = cmd_tx.upgrade() {
                        let _ = tx.send(ActorMsg::AnnouncementLog { generation, entry });
                    }
                });
                let handle = EndpointAnnouncementHandle::spawn(
                    identity,
                    self.ports.announcement_channels.clone(),
                    self.opts.announcement_config.clone(),
                    on_log,
                );
                handle.update_target(Some(target));
                self.announcement = Some(handle);
            }
            RemoteTunnelState::Disabled => {
                self.stop_announcement();
            }
            RemoteTunnelState::Connecting { .. }
            | RemoteTunnelState::Reconnecting { .. }
            | RemoteTunnelState::Error { .. } => {
                if let Some(ref handle) = self.announcement {
                    handle.update_target(None);
                }
            }
        }
    }

    fn push_and_broadcast_log(&mut self, entry: TunnelLogEntry) {
        push_tunnel_log_entry(&mut self.logs, entry);
        let state = self.state.clone();
        let logs: Vec<TunnelLogEntry> = self.logs.iter().cloned().collect();
        self.publish_snapshot();
        self.ports
            .host
            .broadcast_remote_tunnel_status(&state, &logs);
    }

    fn publish_snapshot(&self) {
        let snap = RemoteAccessSnapshot {
            state: self.state.clone(),
            logs: self.logs.iter().cloned().collect(),
            listen_addr: self.listen_addr.clone(),
            fixed_url_identity: self.identity.clone(),
        };
        let _ = self.snapshot_tx.send(snap);
    }
}

fn push_tunnel_log_entry(logs: &mut VecDeque<TunnelLogEntry>, mut entry: TunnelLogEntry) {
    entry.message = sanitize_log_message(&entry.message);
    while logs.len() >= MAX_TUNNEL_LOG_ENTRIES {
        logs.pop_front();
    }
    logs.push_back(entry);
}

pub(crate) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use dorat_core::protocol::TunnelProvider;
    use dorat_tunnel::{
        TunnelBackend, TunnelHttpRequest, TunnelHttpResponse, TunnelWsDecision, TunnelWsRequest,
        spawn_quick_tunnel_with_backend,
    };
    use tokio::net::TcpListener;

    use crate::announcement::{AnnouncementChannel, MockAnnouncementChannel};

    const PW1: &str = "correct-horse-battery-staple-1";
    const PW2: &str = "correct-horse-battery-staple-2";

    struct NoopOrigin;
    impl TunnelOrigin for NoopOrigin {
        fn handle_http(
            &self,
            _req: TunnelHttpRequest,
        ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send + 'static>> {
            Box::pin(async {
                TunnelHttpResponse::new(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    bytes::Bytes::from_static(b"ok"),
                )
            })
        }
        fn handle_websocket(
            &self,
            _req: TunnelWsRequest,
        ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send + 'static>> {
            Box::pin(async {
                TunnelWsDecision::Reject(TunnelHttpResponse::new(
                    http::StatusCode::FORBIDDEN,
                    http::HeaderMap::new(),
                    bytes::Bytes::from_static(b"no"),
                ))
            })
        }
    }

    struct StubBackend;

    impl TunnelBackend for StubBackend {
        fn provision(
            &self,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<dorat_tunnel::QuickTunnelCredentials, dorat_tunnel::TunnelError>,
                    > + Send,
            >,
        > {
            Box::pin(std::future::pending())
        }

        fn discover_edge_addrs(
            &self,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Vec<std::net::SocketAddr>, dorat_tunnel::TunnelError>>
                    + Send,
            >,
        > {
            Box::pin(std::future::pending())
        }
    }

    #[derive(Default)]
    struct FakeHost {
        password_result: Mutex<Option<Result<EnsuredPassword, String>>>,
        identity: Mutex<Option<FixedUrlIdentity>>,
        bind_count: AtomicUsize,
        kicked_count: AtomicUsize,
        remote_clients: AtomicUsize,
        events: Mutex<Vec<String>>,
        broadcasts: Mutex<Vec<(RemoteTunnelState, Vec<TunnelLogEntry>)>>,
        http_shutdown_flags: Mutex<Vec<Arc<AtomicBool>>>,
    }

    impl FakeHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                identity: Mutex::new(Some(FixedUrlIdentity::generate().unwrap())),
                remote_clients: AtomicUsize::new(1),
                ..Default::default()
            })
        }

        fn set_password_error(&self, err: impl Into<String>) {
            *self.password_result.lock().unwrap() = Some(Err(err.into()));
        }

        fn clear_password_error(&self) {
            *self.password_result.lock().unwrap() = None;
        }
    }

    impl RemoteAccessHost for FakeHost {
        fn ensure_remote_password(&self, configured: &str) -> Result<EnsuredPassword, String> {
            if let Some(res) = self.password_result.lock().unwrap().clone() {
                return res;
            }
            if configured.is_empty() {
                Ok(EnsuredPassword {
                    password: PW1.to_string(),
                    auto_populated: true,
                })
            } else {
                Ok(EnsuredPassword {
                    password: configured.to_string(),
                    auto_populated: false,
                })
            }
        }

        fn load_or_create_identity(&self) -> Result<FixedUrlIdentity, String> {
            self.identity
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| "identity unavailable".to_string())
        }

        fn bind_http(
            &self,
            port: u16,
            _password: &str,
        ) -> Pin<Box<dyn Future<Output = Result<RemoteHttpHandle, String>> + Send + '_>> {
            self.bind_count.fetch_add(1, Ordering::AcqRel);
            self.events.lock().unwrap().push(format!("bind:{port}"));
            Box::pin(async move {
                let listener = TcpListener::bind(("127.0.0.1", port))
                    .await
                    .map_err(|e| e.to_string())?;
                let addr = listener.local_addr().map_err(|e| e.to_string())?;
                let (tx, _rx) = watch::channel(false);
                let flag = Arc::new(AtomicBool::new(false));
                self.http_shutdown_flags
                    .lock()
                    .unwrap()
                    .push(Arc::clone(&flag));
                drop(listener);
                Ok(RemoteHttpHandle::with_shutdown_flag(addr, tx, flag))
            })
        }

        fn make_tunnel_origin(
            &self,
            _shutdown_rx: watch::Receiver<bool>,
            _shutting_down: Arc<AtomicBool>,
        ) -> Arc<dyn TunnelOrigin> {
            Arc::new(NoopOrigin)
        }

        fn notify_remote_clients_shutdown(&self, reason: &str) -> usize {
            self.events
                .lock()
                .unwrap()
                .push(format!("notify_shutdown:{reason}"));
            self.remote_clients.load(Ordering::Acquire)
        }

        fn remote_client_count(&self) -> usize {
            self.remote_clients.load(Ordering::Acquire)
        }

        fn wait_remote_clients_drain(
            &self,
            _timeout: Duration,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.events.lock().unwrap().push("drain".to_string());
            Box::pin(async {})
        }

        fn kick_remote_clients(&self) -> usize {
            self.kicked_count.fetch_add(1, Ordering::AcqRel);
            self.events.lock().unwrap().push("kick".to_string());
            1
        }

        fn broadcast_remote_tunnel_status(
            &self,
            state: &RemoteTunnelState,
            logs: &[TunnelLogEntry],
        ) {
            self.broadcasts
                .lock()
                .unwrap()
                .push((state.clone(), logs.to_vec()));
        }
    }

    fn make_stub_spawner() -> (
        TunnelSpawner,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<Arc<dyn Fn(TunnelEvent) + Send + Sync>>>>,
    ) {
        let spawns = Arc::new(AtomicUsize::new(0));
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let sp = Arc::clone(&spawns);
        let cb = Arc::clone(&callbacks);
        let spawner: TunnelSpawner = Arc::new(move |origin, on_event| {
            sp.fetch_add(1, Ordering::AcqRel);
            cb.lock().unwrap().push(Arc::clone(&on_event));
            spawn_quick_tunnel_with_backend(origin, Arc::new(StubBackend), on_event)
        });
        (spawner, spawns, callbacks)
    }

    fn make_coordinator() -> (
        RemoteAccessCoordinator,
        Arc<AuthGuard>,
        Arc<FakeHost>,
        Arc<MockAnnouncementChannel>,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<Arc<dyn Fn(TunnelEvent) + Send + Sync>>>>,
    ) {
        let auth = Arc::new(AuthGuard::new("", TrustedProxy::None, Vec::new()));
        let host = FakeHost::new();
        let primary = MockAnnouncementChannel::new();
        let (spawner, spawns, callbacks) = make_stub_spawner();
        let coord = RemoteAccessCoordinator::new(
            Arc::clone(&auth),
            RemoteAccessOptions {
                enable_remote_http: true,
                enable_tunnel: true,
                shutdown_drain_timeout: Duration::from_millis(50),
                announcement_config: AnnouncementConfig::default(),
                initial_password: String::new(),
            },
            RemoteAccessPorts {
                host: Arc::clone(&host) as Arc<dyn RemoteAccessHost>,
                tunnel_spawner: spawner,
                announcement_channels: AnnouncementChannels {
                    primary: Arc::clone(&primary) as Arc<dyn AnnouncementChannel>,
                    backup: None,
                },
            },
        );
        (coord, auth, host, primary, spawns, callbacks)
    }

    #[tokio::test(start_paused = true)]
    async fn test_concurrent_reconcile_converges_to_last_request() {
        let (coord, auth, host, _primary, spawns, _cbs) = make_coordinator();
        let r1 = coord.reconcile(RemoteAccessSpec {
            enabled: true,
            port: 0,
            password: PW1.to_string(),
        });
        let r2 = coord.reconcile(RemoteAccessSpec {
            enabled: false,
            port: 0,
            password: PW1.to_string(),
        });
        let r3 = coord.reconcile(RemoteAccessSpec {
            enabled: true,
            port: 0,
            password: PW2.to_string(),
        });
        let (o1, o2, o3) = tokio::join!(r1, r2, r3);
        assert!(o1.is_ok() && o2.is_ok() && o3.is_ok());
        assert!(auth.has_valid_password());
        assert!(coord.snapshot().listen_addr.is_some());
        assert_eq!(spawns.load(Ordering::Acquire), 2);
        assert_eq!(host.bind_count.load(Ordering::Acquire), 2);
        coord.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_fail_closed_error_state_and_log_broadcast() {
        let (coord, auth, host, primary, spawns, cbs) = make_coordinator();
        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        cbs.lock().unwrap()[0](TunnelEvent::StateChanged(RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://fail-closed.trycloudflare.com".to_string(),
            edge_colo: None,
            rtt_ms: None,
        }));
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 1);

        host.set_password_error("config.toml is read-only\nline2");
        let err = coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: String::new(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RemoteAccessError::FailClosed(_)));
        assert!(!auth.has_valid_password());
        let snap = coord.snapshot();
        assert_eq!(snap.listen_addr, None);
        assert_eq!(
            snap.state,
            RemoteTunnelState::Error {
                message: "config.toml is read-only line2".to_string(),
                retry_in_secs: None,
            }
        );
        assert!(
            snap.logs
                .iter()
                .any(|l| l.level == TunnelLogLevel::Error && l.message == "config.toml is read-only line2")
        );
        assert!(host.kicked_count.load(Ordering::Acquire) >= 1);
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        let broadcasts = host.broadcasts.lock().unwrap();
        assert!(broadcasts.iter().any(|(s, _)| matches!(
            s,
            RemoteTunnelState::Error {
                retry_in_secs: None,
                ..
            }
        )));
        drop(broadcasts);

        host.clear_password_error();
        coord.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_tunnel_continuity_across_password_and_port_rotation() {
        let (coord, _auth, host, _primary, spawns, _cbs) = make_coordinator();
        let o1 = coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        let bound_port: u16 = o1
            .listen_addr
            .as_deref()
            .unwrap()
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .port();
        assert_eq!(spawns.load(Ordering::Acquire), 1);
        assert_eq!(host.bind_count.load(Ordering::Acquire), 1);

        // Same bound port + rotated password -> kicks clients, keeps HTTP listener & tunnel.
        let kicked_before = host.kicked_count.load(Ordering::Acquire);
        let o2 = coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: bound_port,
                password: PW2.to_string(),
            })
            .await
            .unwrap();
        assert_eq!(o2.listen_addr, o1.listen_addr);
        assert_eq!(host.bind_count.load(Ordering::Acquire), 1);
        assert_eq!(host.kicked_count.load(Ordering::Acquire), kicked_before + 1);
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        // Port 0 always rebinds HTTP while keeping the running tunnel.
        let o3 = coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW2.to_string(),
            })
            .await
            .unwrap();
        assert!(o3.listen_addr.is_some());
        assert_eq!(host.bind_count.load(Ordering::Acquire), 2);
        assert_eq!(spawns.load(Ordering::Acquire), 1);
        coord.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_stale_generation_fencing_and_no_announcement_after_disabled() {
        let (coord, _auth, _host, primary, _spawns, cbs) = make_coordinator();
        let mut rx = coord.subscribe();

        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        let gen1_cb = Arc::clone(&cbs.lock().unwrap()[0]);

        coord
            .reconcile(RemoteAccessSpec {
                enabled: false,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();

        // Late Connected from gen1 after Disabled MUST be ignored and MUST NOT announce.
        gen1_cb(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://stale.trycloudflare.com".to_string(),
            edge_colo: None,
            rtt_ms: None,
        }));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert_eq!(coord.snapshot().state, RemoteTunnelState::Disabled);
        assert_eq!(primary.records().len(), 0);

        // Re-enable spawns gen2; gen1 events are still dropped, gen2 Connected announces.
        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        let gen2_cb = Arc::clone(&cbs.lock().unwrap()[1]);
        gen1_cb(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://stale2.trycloudflare.com".to_string(),
            edge_colo: None,
            rtt_ms: None,
        }));
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 0);

        gen2_cb(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunlOnline),
            public_url: "https://fresh.tunl.online".to_string(),
            edge_colo: None,
            rtt_ms: None,
        }));
        while !matches!(
            rx.borrow().state,
            RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::TunlOnline),
                ..
            }
        ) {
            rx.changed().await.unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 1);
        assert_eq!(primary.records()[0].announcement.provider, "tunl.online");

        // Disabling stops announcement immediately (no refresh fires at 3600s).
        coord
            .reconcile(RemoteAccessSpec {
                enabled: false,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(7200)).await;
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 1);
        coord.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_outcomes_and_shutdown_ordering() {
        let (coord, _auth, host, _primary, _spawns, _cbs) = make_coordinator();
        assert_eq!(coord.retry_tunnel().await, RetryOutcome::NeedsReconcile);

        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        assert_eq!(coord.retry_tunnel().await, RetryOutcome::WokeActiveTunnel);

        let before_broadcasts = host.broadcasts.lock().unwrap().len();
        host.events.lock().unwrap().clear();
        coord.shutdown().await;
        assert_eq!(coord.snapshot().state, RemoteTunnelState::Disabled);
        assert_eq!(coord.snapshot().listen_addr, None);
        assert_eq!(
            host.events.lock().unwrap().as_slice(),
            &["notify_shutdown:server_shutdown", "drain"]
        );
        assert!(host.http_shutdown_flags.lock().unwrap()[0].load(Ordering::Acquire));
        assert_eq!(
            host.broadcasts.lock().unwrap().len(),
            before_broadcasts,
            "shutdown must not broadcast Disabled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_shutdown_skips_drain_when_no_remote_clients_connected() {
        let (coord, _auth, host, _primary, _spawns, _cbs) = make_coordinator();
        host.remote_clients.store(0, Ordering::Release);
        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();

        host.events.lock().unwrap().clear();
        coord.shutdown().await;
        assert_eq!(coord.snapshot().state, RemoteTunnelState::Disabled);
        assert_eq!(coord.snapshot().listen_addr, None);
        assert_eq!(
            host.events.lock().unwrap().as_slice(),
            &["notify_shutdown:server_shutdown"],
            "shutdown must not await drain when zero remote clients are connected"
        );
        assert!(host.http_shutdown_flags.lock().unwrap()[0].load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn test_log_ring_capped_at_40_sanitized_and_watch_tear_free() {
        let (coord, _auth, _host, _primary, _spawns, cbs) = make_coordinator();
        let mut rx = coord.subscribe();
        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        let cb = Arc::clone(&cbs.lock().unwrap()[0]);
        for i in 0u64..50 {
            cb(TunnelEvent::Log(TunnelLogEntry {
                timestamp_secs: 1_700_000_000 + i,
                level: TunnelLogLevel::Info,
                message: format!("entry-{i:02}\r\nsecond\t\x00\x1b[31m-{}", "é".repeat(250)),
            }));
        }
        while rx.borrow().logs.len() < MAX_TUNNEL_LOG_ENTRIES || rx.borrow().logs.last().unwrap().timestamp_secs < 1_700_000_049 {
            rx.changed().await.unwrap();
        }
        let snap = coord.snapshot();
        assert_eq!(snap.logs.len(), MAX_TUNNEL_LOG_ENTRIES);
        assert_eq!(snap.logs[0].timestamp_secs, 1_700_000_010);
        assert_eq!(snap.logs[39].timestamp_secs, 1_700_000_049);
        for entry in &snap.logs {
            assert!(!entry.message.chars().any(char::is_control));
            assert!(entry.message.chars().count() <= 200);
        }
        coord.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_drop_without_shutdown_aborts_actor_and_releases_handles() {
        let (coord, _auth, host, primary, _spawns, cbs) = make_coordinator();
        coord
            .reconcile(RemoteAccessSpec {
                enabled: true,
                port: 0,
                password: PW1.to_string(),
            })
            .await
            .unwrap();
        let cb = Arc::clone(&cbs.lock().unwrap()[0]);
        cb(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://drop-test.trycloudflare.com".to_string(),
            edge_colo: None,
            rtt_ms: None,
        }));
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 1);
        let rtt_slot = Arc::clone(&coord.rtt_slot);
        let host_weak = Arc::downgrade(&host);
        drop(host);

        // Drop coordinator without calling shutdown().await.
        drop(coord);
        assert!(
            rtt_slot.lock().unwrap().is_none(),
            "Drop must synchronously take and drop QuickTunnelHandle from rtt_slot"
        );
        // Allow aborted actor task to unwind and drop owned HTTP & announcement handles.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            host_weak.upgrade().is_none(),
            "Drop must terminate the actor task and release RemoteAccessHost"
        );
        // Announcement handle must be dropped so no refresh fires at 3600s.
        tokio::time::advance(Duration::from_secs(7200)).await;
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 1);
    }
}
