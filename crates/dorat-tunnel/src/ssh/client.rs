//! `russh 0.66` reverse SSH tunnel client, host-key pinning, keepalive, and stream bridge.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use dorat_core::protocol::TunnelProvider;
use russh::client::{
    self, ChannelOpenHandle, Config, Handler, KeyboardInteractiveAuthResponse, Msg, Session,
};
use russh::keys::{HashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelId, ChannelMsg, ChannelOpenFailure, ChannelStream, Disconnect};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

use super::parser::parse_provider_url_with_rules;
use super::providers::{SshAuthKind, SshControlCommand, SshProviderProfile};
use super::{SshTunnelConfig, SshTunnelProvider, SshTunnelSession};
use crate::error::TunnelError;
use crate::stream::{MAX_CONCURRENT_STREAMS, TunnelIoStream, TunnelOrigin};

const MAX_PRE_READY_LINE_BYTES: usize = 64 * 1024;
const MAX_PRE_READY_TOTAL_BYTES: usize = 256 * 1024;
const MAX_KBD_INTERACTIVE_ROUNDS: usize = 4;
const SHUTDOWN_DISCONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// `russh`-backed implementation of [`SshTunnelProvider`].
#[derive(Debug, Clone)]
pub struct RusshTunnelProvider {
    profile: SshProviderProfile,
    semaphore: Option<Arc<Semaphore>>,
}

impl RusshTunnelProvider {
    pub fn from_profile(profile: SshProviderProfile) -> Self {
        Self {
            profile,
            semaphore: None,
        }
    }

    /// Injects a custom stream-concurrency semaphore (used by tests to inspect available
    /// permits across WebSocket upgrades and saturation).
    pub fn with_semaphore(mut self, semaphore: Arc<Semaphore>) -> Self {
        self.semaphore = Some(semaphore);
        self
    }

    pub fn profile(&self) -> &SshProviderProfile {
        &self.profile
    }
}

impl SshTunnelProvider for RusshTunnelProvider {
    fn provider(&self) -> TunnelProvider {
        self.profile.provider
    }

    fn connect(
        &self,
        origin: Arc<dyn TunnelOrigin>,
        config: SshTunnelConfig,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn SshTunnelSession>, TunnelError>> + Send>> {
        let profile = self.profile.clone();
        let semaphore = self
            .semaphore
            .clone()
            .unwrap_or_else(|| Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS)));
        Box::pin(async move {
            let session = connect_russh_session(profile, origin, config, semaphore).await?;
            Ok(Box::new(session) as Box<dyn SshTunnelSession>)
        })
    }
}

enum StreamCommand {
    Spawn {
        channel_id: ChannelId,
        fut: Pin<Box<dyn Future<Output = ()> + Send>>,
    },
    Close {
        channel_id: ChannelId,
    },
}

/// Wraps a `russh` `ChannelStream<Msg>` together with its `OwnedSemaphorePermit` so the
/// concurrency slot stays held across HTTP `101` WebSocket upgrades until the stream drops.
struct PermittedStream {
    inner: ChannelStream<Msg>,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for PermittedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PermittedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Cancel trigger paired with [`CancellableTcpStream`]. Dropping this guard immediately
/// wakes both read and write sides of the wrapped `TcpStream` and closes the socket so
/// `russh`'s internal `session.run` task terminates even if stalled mid-KEX.
struct TcpCancelGuard {
    read_tx: Option<oneshot::Sender<()>>,
    write_tx: Option<oneshot::Sender<()>>,
}

impl TcpCancelGuard {
    fn cancel(&mut self) {
        if let Some(tx) = self.read_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.write_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for TcpCancelGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct CancellableTcpStream {
    inner: Option<TcpStream>,
    cancel_read_rx: oneshot::Receiver<()>,
    cancel_write_rx: oneshot::Receiver<()>,
    cancelled: bool,
}

impl CancellableTcpStream {
    fn new(stream: TcpStream) -> (Self, TcpCancelGuard) {
        let (read_tx, cancel_read_rx) = oneshot::channel();
        let (write_tx, cancel_write_rx) = oneshot::channel();
        (
            Self {
                inner: Some(stream),
                cancel_read_rx,
                cancel_write_rx,
                cancelled: false,
            },
            TcpCancelGuard {
                read_tx: Some(read_tx),
                write_tx: Some(write_tx),
            },
        )
    }

    fn abort_inner(&mut self) {
        self.cancelled = true;
        // Dropping the `TcpStream` immediately closes the OS socket so the peer observes EOF/FIN.
        let _ = self.inner.take();
    }
}

impl AsyncRead for CancellableTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.cancelled {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "SSH TCP transport cancelled",
            )));
        }
        if Pin::new(&mut self.cancel_read_rx).poll(cx).is_ready() {
            self.abort_inner();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "SSH TCP transport cancelled",
            )));
        }
        match self.inner.as_mut() {
            Some(stream) => Pin::new(stream).poll_read(cx, buf),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "SSH TCP transport cancelled",
            ))),
        }
    }
}

impl AsyncWrite for CancellableTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.cancelled {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH TCP transport cancelled",
            )));
        }
        if Pin::new(&mut self.cancel_write_rx).poll(cx).is_ready() {
            self.abort_inner();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH TCP transport cancelled",
            )));
        }
        match self.inner.as_mut() {
            Some(stream) => Pin::new(stream).poll_write(cx, buf),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH TCP transport cancelled",
            ))),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.cancelled {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH TCP transport cancelled",
            )));
        }
        if Pin::new(&mut self.cancel_write_rx).poll(cx).is_ready() {
            self.abort_inner();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH TCP transport cancelled",
            )));
        }
        match self.inner.as_mut() {
            Some(stream) => Pin::new(stream).poll_flush(cx),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH TCP transport cancelled",
            ))),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.cancelled {
            return Poll::Ready(Ok(()));
        }
        if Pin::new(&mut self.cancel_write_rx).poll(cx).is_ready() {
            self.abort_inner();
            return Poll::Ready(Ok(()));
        }
        match self.inner.as_mut() {
            Some(stream) => Pin::new(stream).poll_shutdown(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

struct SshClientHandler {
    pinned_host_keys: Vec<String>,
    host_key_mismatch: Arc<Mutex<Option<String>>>,
    activated: Arc<AtomicBool>,
    public_hostname: Arc<OnceLock<String>>,
    semaphore: Arc<Semaphore>,
    origin: Arc<dyn TunnelOrigin>,
    stream_tx: mpsc::UnboundedSender<StreamCommand>,
}

impl Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fp = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        if self.pinned_host_keys.iter().any(|pin| pin == &fp) {
            Ok(true)
        } else {
            if let Ok(mut guard) = self.host_key_mismatch.lock() {
                *guard = Some(fp);
            }
            Ok(false)
        }
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self
            .stream_tx
            .send(StreamCommand::Close { channel_id: channel });
        Ok(())
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _connected_address: &str,
        _connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if !self.activated.load(Ordering::Acquire) {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }
        let Some(hostname) = self.public_hostname.get().cloned() else {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };

        let channel_id = channel.id();
        reply.accept().await;
        let permitted = PermittedStream {
            inner: channel.into_stream(),
            _permit: permit,
        };
        let stream: TunnelIoStream = Box::new(permitted);
        let fut = self.origin.serve_http1_stream(hostname, stream);
        let _ = self
            .stream_tx
            .send(StreamCommand::Spawn { channel_id, fut });
        Ok(())
    }
}

struct RusshTunnelSession {
    provider: TunnelProvider,
    public_hostname: String,
    initial_rtt_ms: Option<u32>,
    activated: Arc<AtomicBool>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    closed_rx: watch::Receiver<Option<Result<(), String>>>,
    monitor_task: Mutex<Option<JoinHandle<()>>>,
}

impl SshTunnelSession for RusshTunnelSession {
    fn provider(&self) -> TunnelProvider {
        self.provider
    }

    fn public_hostname(&self) -> &str {
        &self.public_hostname
    }

    fn public_url(&self) -> String {
        format!("https://{}:443", self.public_hostname)
    }

    fn initial_rtt_ms(&self) -> Option<u32> {
        self.initial_rtt_ms
    }

    fn activate(&self) {
        self.activated.store(true, Ordering::Release);
    }

    fn wait_closed(&self) -> Pin<Box<dyn Future<Output = Result<(), TunnelError>> + Send>> {
        let mut rx = self.closed_rx.clone();
        Box::pin(async move {
            loop {
                if let Some(outcome) = rx.borrow().clone() {
                    return match outcome {
                        Ok(()) => Ok(()),
                        Err(msg) => Err(TunnelError::SshClosed(msg)),
                    };
                }
                if rx.changed().await.is_err() {
                    return Err(TunnelError::SshClosed(
                        "SSH session monitor exited".to_string(),
                    ));
                }
            }
        })
    }

    fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            if let Ok(mut guard) = self.shutdown_tx.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(());
            }
            let handle = self
                .monitor_task
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(mut task) = handle
                && tokio::time::timeout(SHUTDOWN_DISCONNECT_TIMEOUT, &mut task)
                    .await
                    .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        })
    }
}

impl Drop for RusshTunnelSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shutdown_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
        if let Ok(mut guard) = self.monitor_task.lock()
            && let Some(task) = guard.take()
        {
            task.abort();
        }
    }
}

async fn connect_russh_session(
    profile: SshProviderProfile,
    origin: Arc<dyn TunnelOrigin>,
    config: SshTunnelConfig,
    semaphore: Arc<Semaphore>,
) -> Result<RusshTunnelSession, TunnelError> {
    tokio::time::timeout(
        config.attempt_timeout,
        connect_russh_session_inner(profile, origin, config, semaphore),
    )
    .await
    .map_err(|_| TunnelError::SshTimeout)?
}

async fn connect_russh_session_inner(
    profile: SshProviderProfile,
    origin: Arc<dyn TunnelOrigin>,
    config: SshTunnelConfig,
    semaphore: Arc<Semaphore>,
) -> Result<RusshTunnelSession, TunnelError> {
    let connect_start = Instant::now();
    let tcp = TcpStream::connect((profile.host.as_ref(), profile.port))
        .await
        .map_err(|e| TunnelError::SshConnect(format!("TCP connect failed: {e}")))?;
    let _ = tcp.set_nodelay(true);

    let (cancellable_tcp, tcp_cancel_guard) = CancellableTcpStream::new(tcp);

    let activated = Arc::new(AtomicBool::new(false));
    let public_hostname_slot = Arc::new(OnceLock::new());
    let host_key_mismatch = Arc::new(Mutex::new(None));
    let (stream_tx, stream_rx) = mpsc::unbounded_channel();

    let handler = SshClientHandler {
        pinned_host_keys: profile
            .pinned_host_key_sha256
            .iter()
            .map(|s| s.to_string())
            .collect(),
        host_key_mismatch: Arc::clone(&host_key_mismatch),
        activated: Arc::clone(&activated),
        public_hostname: Arc::clone(&public_hostname_slot),
        semaphore,
        origin,
        stream_tx,
    };

    let russh_cfg = Arc::new(Config {
        keepalive_interval: Some(config.keepalive_interval),
        keepalive_max: config.keepalive_max,
        inactivity_timeout: None,
        nodelay: true,
        ..Default::default()
    });

    let mut handle = match client::connect_stream(russh_cfg, cancellable_tcp, handler).await {
        Ok(h) => h,
        Err(err) => {
            if let Some(fp) = host_key_mismatch.lock().ok().and_then(|mut g| g.take()) {
                return Err(TunnelError::SshHostKeyMismatch {
                    provider: profile.provider.display_name(),
                    fingerprint: fp,
                });
            }
            return Err(TunnelError::SshConnect(format!(
                "SSH handshake failed: {err}"
            )));
        }
    };

    let initial_rtt_ms = Some(u32::try_from(connect_start.elapsed().as_millis()).unwrap_or(u32::MAX));

    authenticate(&mut handle, &profile).await?;

    handle
        .tcpip_forward("", 80)
        .await
        .map_err(|e| TunnelError::SshProtocol(format!("tcpip_forward failed: {e}")))?;

    let control_channel = handle
        .channel_open_session()
        .await
        .map_err(|e| TunnelError::SshProtocol(format!("control channel open failed: {e}")))?;

    match &profile.control_command {
        SshControlCommand::Exec(cmd) => {
            control_channel
                .exec(true, cmd.as_bytes())
                .await
                .map_err(|e| TunnelError::SshProtocol(format!("control exec failed: {e}")))?;
        }
        SshControlCommand::Shell => {
            control_channel
                .request_shell(true)
                .await
                .map_err(|e| TunnelError::SshProtocol(format!("control shell failed: {e}")))?;
        }
    }

    // Immediately drop the write half so no `Sender<Msg>` clone keeps `session.run` alive.
    let (mut ctrl_rx, ctrl_tx) = control_channel.split();
    drop(ctrl_tx);

    let allowed_suffixes: Vec<&str> = profile.allowed_suffixes.iter().map(|s| s.as_ref()).collect();
    let denied_hosts: Vec<&str> = profile.denied_hosts.iter().map(|s| s.as_ref()).collect();

    let public_hostname = discover_public_hostname(
        profile.provider,
        &mut ctrl_rx,
        &allowed_suffixes,
        &denied_hosts,
    )
    .await?;

    let _ = public_hostname_slot.set(public_hostname.clone());

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (closed_tx, closed_rx) = watch::channel(None);

    let monitor_task = tokio::spawn(run_session_monitor(
        handle,
        ctrl_rx,
        shutdown_rx,
        stream_rx,
        tcp_cancel_guard,
        closed_tx,
    ));

    Ok(RusshTunnelSession {
        provider: profile.provider,
        public_hostname,
        initial_rtt_ms,
        activated,
        shutdown_tx: Mutex::new(Some(shutdown_tx)),
        closed_rx,
        monitor_task: Mutex::new(Some(monitor_task)),
    })
}

async fn authenticate(
    handle: &mut client::Handle<SshClientHandler>,
    profile: &SshProviderProfile,
) -> Result<(), TunnelError> {
    match profile.auth {
        SshAuthKind::None => {
            let res = handle
                .authenticate_none(profile.username.as_ref())
                .await
                .map_err(|e| TunnelError::SshAuth(format!("none auth error: {e}")))?;
            if !res.success() {
                return Err(TunnelError::SshAuth(format!(
                    "{} rejected none authentication",
                    profile.provider.display_name()
                )));
            }
            Ok(())
        }
        SshAuthKind::KeyboardInteractiveEmpty => {
            let mut resp = handle
                .authenticate_keyboard_interactive_start(profile.username.as_ref(), None)
                .await
                .map_err(|e| TunnelError::SshAuth(format!("keyboard-interactive start failed: {e}")))?;
            for _ in 0..MAX_KBD_INTERACTIVE_ROUNDS {
                match resp {
                    KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    KeyboardInteractiveAuthResponse::Failure { .. } => {
                        return Err(TunnelError::SshAuth(format!(
                            "{} rejected keyboard-interactive authentication",
                            profile.provider.display_name()
                        )));
                    }
                    KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        let answers = vec![String::new(); prompts.len()];
                        resp = handle
                            .authenticate_keyboard_interactive_respond(answers)
                            .await
                            .map_err(|e| {
                                TunnelError::SshAuth(format!(
                                    "keyboard-interactive respond failed: {e}"
                                ))
                            })?;
                    }
                }
            }
            Err(TunnelError::SshAuth(format!(
                "{} exceeded maximum keyboard-interactive rounds",
                profile.provider.display_name()
            )))
        }
    }
}

async fn discover_public_hostname(
    provider: TunnelProvider,
    ctrl_rx: &mut russh::ChannelReadHalf,
    allowed_suffixes: &[&str],
    denied_hosts: &[&str],
) -> Result<String, TunnelError> {
    let mut total_bytes = 0usize;
    let mut stdout_buf = (Vec::<u8>::new(), false);
    let mut stderr_buf = (Vec::<u8>::new(), false);

    let feed_stream =
        |data: &[u8], (line_buf, line_overflowed): &mut (Vec<u8>, bool)| -> Option<String> {
            for &b in data {
                if b == b'\n' || b == b'\r' {
                    if !*line_overflowed && !line_buf.is_empty() {
                        let line = String::from_utf8_lossy(line_buf);
                        if let Some(host) = parse_provider_url_with_rules(
                            provider,
                            &line,
                            allowed_suffixes,
                            denied_hosts,
                        ) {
                            return Some(host);
                        }
                    }
                    line_buf.clear();
                    *line_overflowed = false;
                } else if !*line_overflowed {
                    if line_buf.len() < MAX_PRE_READY_LINE_BYTES {
                        line_buf.push(b);
                    } else {
                        *line_overflowed = true;
                        line_buf.clear();
                    }
                }
            }
            None
        };

    let flush_stream = |(line_buf, line_overflowed): &(Vec<u8>, bool)| -> Option<String> {
        if !*line_overflowed && !line_buf.is_empty() {
            let line = String::from_utf8_lossy(line_buf);
            parse_provider_url_with_rules(provider, &line, allowed_suffixes, denied_hosts)
        } else {
            None
        }
    };

    while let Some(msg) = ctrl_rx.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_PRE_READY_TOTAL_BYTES {
                    return Err(TunnelError::SshProtocol(format!(
                        "{} exceeded pre-ready control output limit",
                        provider.display_name()
                    )));
                }
                if let Some(host) = feed_stream(data.as_ref(), &mut stdout_buf) {
                    return Ok(host);
                }
            }
            ChannelMsg::ExtendedData { data, .. } => {
                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_PRE_READY_TOTAL_BYTES {
                    return Err(TunnelError::SshProtocol(format!(
                        "{} exceeded pre-ready control output limit",
                        provider.display_name()
                    )));
                }
                if let Some(host) = feed_stream(data.as_ref(), &mut stderr_buf) {
                    return Ok(host);
                }
            }
            ChannelMsg::Eof | ChannelMsg::Close | ChannelMsg::ExitStatus { .. } => {
                if let Some(host) =
                    flush_stream(&stdout_buf).or_else(|| flush_stream(&stderr_buf))
                {
                    return Ok(host);
                }
                return Err(TunnelError::SshProtocol(format!(
                    "{} control channel closed before publishing public URL",
                    provider.display_name()
                )));
            }
            _ => {}
        }
    }

    Err(TunnelError::SshProtocol(format!(
        "{} control channel ended before publishing public URL",
        provider.display_name()
    )))
}

async fn run_session_monitor(
    mut handle: client::Handle<SshClientHandler>,
    mut ctrl_rx: russh::ChannelReadHalf,
    mut shutdown_rx: oneshot::Receiver<()>,
    mut stream_rx: mpsc::UnboundedReceiver<StreamCommand>,
    mut tcp_cancel_guard: TcpCancelGuard,
    closed_tx: watch::Sender<Option<Result<(), String>>>,
) {
    let mut stream_tasks: JoinSet<ChannelId> = JoinSet::new();
    let mut stream_abort_handles: HashMap<ChannelId, AbortHandle> = HashMap::new();
    let mut stream_rx_closed = false;

    let outcome: Result<(), String> = loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => {
                let _ = tokio::time::timeout(
                    SHUTDOWN_DISCONNECT_TIMEOUT,
                    handle.disconnect(Disconnect::ByApplication, "", ""),
                )
                .await;
                break Ok(());
            }
            res = &mut handle => {
                break match res {
                    Ok(()) => Err("SSH transport disconnected by remote".to_string()),
                    Err(e) => Err(format!("SSH transport error: {e}")),
                };
            }
            ctrl_msg = ctrl_rx.wait() => {
                match ctrl_msg {
                    Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                        break Err("SSH control channel closed by remote".to_string());
                    }
                    Some(_) => {
                        // Drain control output continuously to avoid SSH window saturation.
                    }
                }
            }
            cmd = stream_rx.recv(), if !stream_rx_closed => {
                match cmd {
                    Some(StreamCommand::Spawn { channel_id, fut }) => {
                        let abort_handle = stream_tasks.spawn(async move {
                            fut.await;
                            channel_id
                        });
                        stream_abort_handles.insert(channel_id, abort_handle);
                    }
                    Some(StreamCommand::Close { channel_id }) => {
                        if let Some(abort_handle) = stream_abort_handles.remove(&channel_id) {
                            abort_handle.abort();
                        }
                    }
                    None => {
                        stream_rx_closed = true;
                    }
                }
            }
            Some(joined) = stream_tasks.join_next(), if !stream_tasks.is_empty() => {
                if let Ok(channel_id) = joined {
                    stream_abort_handles.remove(&channel_id);
                }
            }
        }
    };

    tcp_cancel_guard.cancel();
    stream_tasks.abort_all();
    while stream_tasks.join_next().await.is_some() {}
    stream_abort_handles.clear();

    let _ = closed_tx.send(Some(outcome));
}
