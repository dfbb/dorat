use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ipnet::IpNet;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::protocol::DEFAULT_REMOTE_PORT;

pub const MIN_REMOTE_PASSWORD_LEN: usize = 12;
pub const REMOTE_PASSWORD_GENERATED_LEN: usize = 32;
pub const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
pub const MAX_SESSIONS: usize = 64;

pub const SESSION_COOKIE_NAME: &str = "dorat_remote_session";
pub const REMOTE_PASSWORD_HEADER: &str = "X-Remote-Password";
pub const PER_IP_MAX_FAILS: usize = 5;
pub const GLOBAL_MAX_FAILS: usize = 20;
pub const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

const MAX_TRACKED_IPS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecurityError {
    #[error(
        "invalid trusted_proxy setting '{0}': expected 'none', 'cloudflare', or 'xff:<hops>' (hops >= 1)"
    )]
    InvalidTrustedProxy(String),
    #[error("invalid CIDR '{0}': {1}")]
    InvalidCidr(String, String),
    #[error("remote password must be at least {MIN_REMOTE_PASSWORD_LEN} characters")]
    PasswordTooShort,
    #[error("invalid remote URL '{0}': {1}")]
    InvalidRemoteUrl(String, String),
    #[error(
        "refusing insecure plain HTTP/WS connection to non-loopback host '{host}'; use HTTPS or pass --allow-insecure-http"
    )]
    InsecureNonLoopbackHttp { host: String },
    #[error("random bytes generation failed: {0}")]
    RandomFailure(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TrustedProxy {
    #[default]
    None,
    Cloudflare,
    Xff(usize),
}

impl TrustedProxy {
    pub fn parse(raw: &str) -> Result<Self, SecurityError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        if trimmed.eq_ignore_ascii_case("cloudflare") {
            return Ok(Self::Cloudflare);
        }
        if trimmed.len() > 4
            && trimmed
                .as_bytes()
                .get(..4)
                .is_some_and(|head| head.eq_ignore_ascii_case(b"xff:"))
        {
            let hops: usize = trimmed[4..]
                .trim()
                .parse()
                .map_err(|_| SecurityError::InvalidTrustedProxy(raw.to_string()))?;
            if hops == 0 {
                return Err(SecurityError::InvalidTrustedProxy(raw.to_string()));
            }
            return Ok(Self::Xff(hops));
        }
        Err(SecurityError::InvalidTrustedProxy(raw.to_string()))
    }
}

impl FromStr for TrustedProxy {
    type Err = SecurityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthResult {
    Allowed,
    InvalidPassword,
    RateLimited { retry_after_secs: u64 },
}

#[derive(Debug, Clone, Copy)]
struct SessionRecord {
    seq: u64,
    created_at: Instant,
    expires_at: Instant,
}

struct AuthGuardInner {
    password_sha256: Option<[u8; 32]>,
    trusted_proxy: TrustedProxy,
    trusted_cidrs: Vec<IpNet>,
    per_ip_fails: HashMap<IpAddr, VecDeque<Instant>>,
    global_fails: VecDeque<Instant>,
    sessions: HashMap<[u8; 32], SessionRecord>,
    next_session_seq: u64,
}

/// Thread-safe authentication, rate-limiting, proxy-header validation, strict Origin
/// checking, and session cookie store shared across HTTP & WebSocket handlers.
pub struct AuthGuard {
    inner: Mutex<AuthGuardInner>,
}

impl fmt::Debug for AuthGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("AuthGuard")
            .field("password_configured", &guard.password_sha256.is_some())
            .field("trusted_proxy", &guard.trusted_proxy)
            .field("trusted_cidrs", &guard.trusted_cidrs)
            .field("active_sessions", &guard.sessions.len())
            .finish()
    }
}

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let out = hasher.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn hash_if_valid_password(password: &str) -> Option<[u8; 32]> {
    if password.chars().count() >= MIN_REMOTE_PASSWORD_LEN {
        Some(sha256_bytes(password.as_bytes()))
    } else {
        None
    }
}

/// Converts IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) into their canonical `IpAddr::V4`.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    canonical_ip(ip).is_loopback()
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);

    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return is_loopback_ip(ip);
    }
    false
}

pub fn validate_password_strength(password: &str) -> Result<(), SecurityError> {
    if password.chars().count() < MIN_REMOTE_PASSWORD_LEN {
        return Err(SecurityError::PasswordTooShort);
    }
    Ok(())
}

/// Generates a 32-character URL-safe base64 remote password (192-bit CSPRNG entropy).
pub fn generate_remote_password() -> Result<String, SecurityError> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|e| SecurityError::RandomFailure(e.to_string()))?;
    let password = URL_SAFE_NO_PAD.encode(raw);
    debug_assert_eq!(password.len(), REMOTE_PASSWORD_GENERATED_LEN);
    Ok(password)
}

pub fn parse_cidrs(cidrs: &[String]) -> Result<Vec<IpNet>, SecurityError> {
    let mut out = Vec::with_capacity(cidrs.len());
    for raw in cidrs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let net: IpNet = trimmed
            .parse()
            .map_err(|e: ipnet::AddrParseError| SecurityError::InvalidCidr(raw.clone(), e.to_string()))?;
        out.push(net);
    }
    Ok(out)
}

pub fn validate_remote_bind_addr(
    bind_addr: &str,
    allow_insecure_http: bool,
) -> Result<IpAddr, SecurityError> {
    let trimmed = bind_addr.trim();
    let ip: IpAddr = if trimmed.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed)
            .parse()
            .map_err(|e: std::net::AddrParseError| {
                SecurityError::InvalidRemoteUrl(bind_addr.to_string(), e.to_string())
            })?
    };

    if !is_loopback_ip(ip) && !allow_insecure_http {
        return Err(SecurityError::InsecureNonLoopbackHttp {
            host: trimmed.to_string(),
        });
    }
    Ok(ip)
}

fn prune_window(queue: &mut VecDeque<Instant>, now: Instant) {
    while let Some(&front) = queue.front() {
        if now.saturating_duration_since(front) >= RATE_LIMIT_WINDOW {
            queue.pop_front();
        } else {
            break;
        }
    }
}

fn retry_after_from_oldest(oldest: Option<&Instant>, now: Instant) -> u64 {
    match oldest {
        Some(&t) => {
            let elapsed = now.saturating_duration_since(t);
            let remaining = RATE_LIMIT_WINDOW.saturating_sub(elapsed);
            let secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
            secs.max(1)
        }
        None => 1,
    }
}

fn prune_expired_sessions(sessions: &mut HashMap<[u8; 32], SessionRecord>, now: Instant) {
    sessions.retain(|_, rec| now < rec.expires_at);
}

fn parse_forwarded_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return Some(canonical_ip(ip));
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(canonical_ip(sock.ip()));
    }
    None
}

fn select_proxy_header_value(header: &str, mode: TrustedProxy) -> Option<&str> {
    let parts: Vec<&str> = header
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    match mode {
        TrustedProxy::None => None,
        TrustedProxy::Cloudflare => parts.last().copied(),
        TrustedProxy::Xff(hops) => {
            if hops == 0 {
                return None;
            }
            if parts.len() >= hops {
                Some(parts[parts.len() - hops])
            } else {
                parts.last().copied()
            }
        }
    }
}

fn parse_strict_port(port_str: &str) -> Option<u16> {
    if !(1..=5).contains(&port_str.len()) || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let p: u16 = port_str.parse().ok()?;
    (p != 0).then_some(p)
}

pub(crate) fn parse_authority_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let s = authority.trim();
    if s.is_empty()
        || s.contains('@')
        || s.contains('/')
        || s.contains('?')
        || s.contains('#')
        || s.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }

    if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        let ipv6_str = &rest[..close];
        let ipv6: Ipv6Addr = ipv6_str.parse().ok()?;
        let after = &rest[close + 1..];
        let port = if after.is_empty() {
            default_port
        } else {
            let port_str = after.strip_prefix(':')?;
            parse_strict_port(port_str)?
        };
        return Some((format!("[{ipv6}]"), port));
    }

    // Reject unbracketed IPv6 in Origin/Host header (multiple colons)
    let colon_count = s.bytes().filter(|&b| b == b':').count();
    if colon_count > 1 {
        return None;
    }

    let (host, port) = if let Some((h, p_str)) = s.split_once(':') {
        let p = parse_strict_port(p_str)?;
        (h, p)
    } else {
        (s, default_port)
    };

    if host.is_empty() {
        return None;
    }

    Some((host.to_ascii_lowercase(), port))
}

fn parse_strict_origin(origin: &str) -> Option<(&'static str, String, u16)> {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let (scheme_raw, authority) = trimmed.split_once("://")?;
    let (scheme, default_port) = if scheme_raw.eq_ignore_ascii_case("http") {
        ("http", 80u16)
    } else if scheme_raw.eq_ignore_ascii_case("https") {
        ("https", 443u16)
    } else {
        return None;
    };
    let (host, port) = parse_authority_host_port(authority, default_port)?;
    Some((scheme, host, port))
}

impl AuthGuard {
    pub fn new(password: &str, trusted_proxy: TrustedProxy, trusted_cidrs: Vec<IpNet>) -> Self {
        Self {
            inner: Mutex::new(AuthGuardInner {
                password_sha256: hash_if_valid_password(password),
                trusted_proxy,
                trusted_cidrs,
                per_ip_fails: HashMap::new(),
                global_fails: VecDeque::new(),
                sessions: HashMap::new(),
                next_session_seq: 0,
            }),
        }
    }

    pub fn from_config(
        password: &str,
        trusted_proxy: &str,
        trusted_cidrs: &[String],
    ) -> Result<Self, SecurityError> {
        let proxy = TrustedProxy::parse(trusted_proxy)?;
        let cidrs = parse_cidrs(trusted_cidrs)?;
        Ok(Self::new(password, proxy, cidrs))
    }

    pub fn has_valid_password(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.password_sha256.is_some()
    }

    pub fn trusted_proxy(&self) -> TrustedProxy {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.trusted_proxy
    }

    pub fn update_proxy_policy(&self, trusted_proxy: TrustedProxy, trusted_cidrs: Vec<IpNet>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.trusted_proxy = trusted_proxy;
        inner.trusted_cidrs = trusted_cidrs;
    }

    /// Replaces the configured password and immediately revokes all existing sessions.
    pub fn update_password(&self, new_password: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.password_sha256 = hash_if_valid_password(new_password);
        inner.sessions.clear();
    }

    /// Constant-time SHA-256 password verification protected by both per-IP (5/60s)
    /// and global (20/60s) sliding-window rate limits.
    pub fn verify_password(&self, client_ip: IpAddr, candidate: &str) -> AuthResult {
        self.verify_password_at(client_ip, candidate, Instant::now())
    }

    pub fn verify_password_at(
        &self,
        client_ip: IpAddr,
        candidate: &str,
        now: Instant,
    ) -> AuthResult {
        let ip = canonical_ip(client_ip);
        let candidate_hash = sha256_bytes(candidate.as_bytes());

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        prune_window(&mut inner.global_fails, now);
        if let Some(ip_q) = inner.per_ip_fails.get_mut(&ip) {
            prune_window(ip_q, now);
            if ip_q.len() >= PER_IP_MAX_FAILS {
                let retry_after_secs = retry_after_from_oldest(ip_q.front(), now);
                return AuthResult::RateLimited { retry_after_secs };
            }
        }
        if inner.global_fails.len() >= GLOBAL_MAX_FAILS {
            let retry_after_secs = retry_after_from_oldest(inner.global_fails.front(), now);
            return AuthResult::RateLimited { retry_after_secs };
        }

        let matched = match inner.password_sha256 {
            Some(expected) => bool::from(expected.ct_eq(&candidate_hash)),
            None => {
                // Still perform constant-time compare against a dummy digest.
                let _ = [0u8; 32].ct_eq(&candidate_hash);
                false
            }
        };

        if matched {
            inner.per_ip_fails.remove(&ip);
            return AuthResult::Allowed;
        }

        // Bound map cardinality against distributed IP floods.
        if inner.per_ip_fails.len() >= MAX_TRACKED_IPS && !inner.per_ip_fails.contains_key(&ip) {
            inner.per_ip_fails.retain(|_, q| {
                prune_window(q, now);
                !q.is_empty()
            });
            if inner.per_ip_fails.len() >= MAX_TRACKED_IPS
                && let Some(oldest_ip) = inner
                    .per_ip_fails
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied())
                    .map(|(&k, _)| k)
            {
                inner.per_ip_fails.remove(&oldest_ip);
            }
        }

        inner.per_ip_fails.entry(ip).or_default().push_back(now);
        inner.global_fails.push_back(now);
        AuthResult::InvalidPassword
    }

    /// Returns true only if `peer_ip` is loopback or contained in `trusted_cidrs`.
    pub fn is_trusted_proxy_peer(&self, peer_ip: IpAddr) -> bool {
        let canon = canonical_ip(peer_ip);
        if canon.is_loopback() {
            return true;
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .trusted_cidrs
            .iter()
            .any(|cidr| cidr.contains(&canon) || cidr.contains(&peer_ip))
    }

    /// Extracts the client IP used for rate limiting.
    ///
    /// Proxy headers are ignored completely unless `trusted_proxy != None` AND
    /// `is_trusted_proxy_peer(peer_ip)` is true.
    pub fn extract_client_ip(
        &self,
        peer_ip: IpAddr,
        cf_connecting_ip: Option<&str>,
        x_forwarded_for: Option<&str>,
    ) -> IpAddr {
        let peer = canonical_ip(peer_ip);
        let mode = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let trusted_peer = peer.is_loopback()
                || inner
                    .trusted_cidrs
                    .iter()
                    .any(|cidr| cidr.contains(&peer) || cidr.contains(&peer_ip));
            if !trusted_peer {
                return peer;
            }
            inner.trusted_proxy
        };

        match mode {
            TrustedProxy::None => peer,
            TrustedProxy::Cloudflare => cf_connecting_ip
                .and_then(parse_forwarded_ip)
                .unwrap_or(peer),
            TrustedProxy::Xff(hops) => {
                let Some(xff) = x_forwarded_for else {
                    return peer;
                };
                let parts: Vec<&str> = xff
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if hops == 0 || parts.len() < hops {
                    return peer;
                }
                parse_forwarded_ip(parts[parts.len() - hops]).unwrap_or(peer)
            }
        }
    }

    /// Determines whether the external client connection is HTTPS (either direct TLS or
    /// `X-Forwarded-Proto: https` from a trusted proxy peer under a non-`None` proxy policy).
    pub fn is_https_request(
        &self,
        is_direct_tls: bool,
        peer_ip: IpAddr,
        x_forwarded_proto: Option<&str>,
    ) -> bool {
        if is_direct_tls {
            return true;
        }
        let peer = canonical_ip(peer_ip);
        let mode = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let trusted_peer = peer.is_loopback()
                || inner
                    .trusted_cidrs
                    .iter()
                    .any(|cidr| cidr.contains(&peer) || cidr.contains(&peer_ip));
            if !trusted_peer || inner.trusted_proxy == TrustedProxy::None {
                return false;
            }
            inner.trusted_proxy
        };

        let Some(xfp) = x_forwarded_proto else {
            return false;
        };
        select_proxy_header_value(xfp, mode)
            .map(|proto| proto.eq_ignore_ascii_case("https"))
            .unwrap_or(false)
    }

    /// Strictly validates `Origin` against the trusted external `scheme + host` (with
    /// default port 80/443 normalization). Rejects missing, empty, or `"null"` `Origin`.
    pub fn validate_origin(
        &self,
        origin: Option<&str>,
        host_header: Option<&str>,
        x_forwarded_host: Option<&str>,
        x_forwarded_proto: Option<&str>,
        is_direct_tls: bool,
        peer_ip: IpAddr,
    ) -> bool {
        let Some(origin_raw) = origin else {
            return false;
        };
        let Some((origin_scheme, origin_host, origin_port)) = parse_strict_origin(origin_raw)
        else {
            return false;
        };

        let peer = canonical_ip(peer_ip);
        let trusted_mode = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let trusted_peer = peer.is_loopback()
                || inner
                    .trusted_cidrs
                    .iter()
                    .any(|cidr| cidr.contains(&peer) || cidr.contains(&peer_ip));
            if trusted_peer {
                inner.trusted_proxy
            } else {
                TrustedProxy::None
            }
        };

        let expected_https = if is_direct_tls {
            true
        } else if trusted_mode != TrustedProxy::None {
            x_forwarded_proto
                .and_then(|xfp| select_proxy_header_value(xfp, trusted_mode))
                .map(|p| p.eq_ignore_ascii_case("https"))
                .unwrap_or(false)
        } else {
            false
        };

        let (expected_scheme, expected_default_port) = if expected_https {
            ("https", 443u16)
        } else {
            ("http", 80u16)
        };

        if origin_scheme != expected_scheme {
            return false;
        }

        let expected_authority = if trusted_mode != TrustedProxy::None {
            x_forwarded_host
                .and_then(|xfh| select_proxy_header_value(xfh, trusted_mode))
                .or(host_header.map(str::trim).filter(|s| !s.is_empty()))
        } else {
            host_header.map(str::trim).filter(|s| !s.is_empty())
        };

        let Some(expected_authority) = expected_authority else {
            return false;
        };
        let Some((expected_host, expected_port)) =
            parse_authority_host_port(expected_authority, expected_default_port)
        else {
            return false;
        };

        origin_host == expected_host && origin_port == expected_port
    }

    /// Issues a new 32-byte cryptographically random base64url session token (7-day TTL,
    /// capped at `MAX_SESSIONS = 64` evicting the oldest session).
    pub fn issue_session(&self) -> Result<String, SecurityError> {
        self.issue_session_at(Instant::now())
    }

    pub fn issue_session_at(&self, now: Instant) -> Result<String, SecurityError> {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|e| SecurityError::RandomFailure(e.to_string()))?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        let token_hash = sha256_bytes(token.as_bytes());

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired_sessions(&mut inner.sessions, now);

        while inner.sessions.len() >= MAX_SESSIONS {
            let oldest_key = inner
                .sessions
                .iter()
                .min_by_key(|(_, rec)| (rec.created_at, rec.seq))
                .map(|(&k, _)| k);
            if let Some(k) = oldest_key {
                inner.sessions.remove(&k);
            } else {
                break;
            }
        }

        inner.next_session_seq = inner.next_session_seq.wrapping_add(1);
        let seq = inner.next_session_seq;
        inner.sessions.insert(
            token_hash,
            SessionRecord {
                seq,
                created_at: now,
                expires_at: now + SESSION_TTL,
            },
        );
        Ok(token)
    }

    pub fn validate_session(&self, token: &str) -> bool {
        self.validate_session_at(token, Instant::now())
    }

    pub fn validate_session_at(&self, token: &str, now: Instant) -> bool {
        if token.is_empty() {
            return false;
        }
        let token_hash = sha256_bytes(token.as_bytes());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired_sessions(&mut inner.sessions, now);
        inner.sessions.contains_key(&token_hash)
    }

    pub fn revoke_session(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let token_hash = sha256_bytes(token.as_bytes());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sessions.remove(&token_hash).is_some()
    }

    pub fn revoke_all_sessions(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let count = inner.sessions.len();
        inner.sessions.clear();
        count
    }

    pub fn active_session_count(&self) -> usize {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired_sessions(&mut inner.sessions, now);
        inner.sessions.len()
    }
}

/// Formats a `Set-Cookie` header value for the remote session cookie.
pub fn format_session_cookie(token: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        SESSION_TTL.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Formats a `Set-Cookie` header value that expires/clears the remote session cookie.
pub fn format_clear_session_cookie(secure: bool) -> String {
    let mut cookie =
        format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Extracts the `dorat_remote_session` cookie value from a raw `Cookie` header.
pub fn extract_session_cookie(cookie_header: &str) -> Option<String> {
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        if let Some((name, value)) = trimmed.split_once('=')
            && name.trim() == SESSION_COOKIE_NAME
        {
            let v = value.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NormalizedRemoteUrl {
    pub http_base: String,
    pub ws_url: String,
    pub is_loopback: bool,
    pub is_tls: bool,
}

impl NormalizedRemoteUrl {
    pub fn display_host(&self) -> String {
        self.http_base.clone()
    }
}

/// Returns everything before the first `#` so error and debug messages never leak `#token=...`.
pub fn strip_url_fragment(raw: &str) -> &str {
    match raw.split_once('#') {
        Some((before, _)) => before,
        None => raw,
    }
}

fn is_rfc3986_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn percent_encode_rfc3986(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if is_rfc3986_unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_once_strict(encoded: &str) -> Result<String, &'static str> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("malformed percent-encoding in token fragment");
            }
            let hi = decode_hex_nibble(bytes[i + 1])
                .ok_or("malformed percent-encoding in token fragment")?;
            let lo = decode_hex_nibble(bytes[i + 2])
                .ok_or("malformed percent-encoding in token fragment")?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).map_err(|_| "token fragment is not valid UTF-8")?;
    if decoded.is_empty() {
        return Err("empty token in URL fragment");
    }
    if decoded.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("token fragment must not contain whitespace or control characters");
    }
    Ok(decoded)
}

fn ensure_explicit_port(base: &str) -> String {
    let Some((scheme, rest)) = base.split_once("://") else {
        return base.to_string();
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        "443"
    } else if scheme.eq_ignore_ascii_case("http") {
        "80"
    } else {
        return base.to_string();
    };

    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(authority_end);
    if authority.is_empty() {
        return base.to_string();
    }

    let has_port = if let Some(after_open) = authority.strip_prefix('[') {
        match after_open.find(']') {
            Some(close) => after_open[close + 1..].starts_with(':'),
            None => return base.to_string(),
        }
    } else {
        authority.contains(':')
    };

    if has_port {
        base.to_string()
    } else {
        format!("{scheme}://{authority}:{default_port}{suffix}")
    }
}

/// Formats `{base}/#token={encoded}` with trailing `/` stripped on `base_url`, explicit `:443` /
/// `:80` enforced on portless `https://` / `http://` URLs, and every byte outside RFC 3986
/// unreserved (`[A-Za-z0-9._~-]`) UTF-8 percent-encoded as uppercase `%XX`.
pub fn format_remote_url_with_token(base_url: &str, token: &str) -> String {
    let base = ensure_explicit_port(base_url.trim().trim_end_matches('/'));
    let encoded = percent_encode_rfc3986(token);
    format!("{base}/#token={encoded}")
}

/// Parses a `--remote-host` URL that may optionally carry a `#token=<secret>` fragment.
///
/// Never embeds the raw `#...` fragment in returned `SecurityError` values.
pub fn parse_remote_host_with_token(
    raw: &str,
    allow_insecure_http: bool,
) -> Result<(NormalizedRemoteUrl, Option<String>), SecurityError> {
    let trimmed = raw.trim();
    let safe_base = strip_url_fragment(trimmed);

    if trimmed.is_empty() {
        return Err(SecurityError::InvalidRemoteUrl(
            String::new(),
            "empty host".to_string(),
        ));
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(SecurityError::InvalidRemoteUrl(
            safe_base.to_string(),
            "contains whitespace or control characters".to_string(),
        ));
    }

    let (base, fragment) = match trimmed.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (trimmed, None),
    };

    if base.contains('?') {
        return Err(SecurityError::InvalidRemoteUrl(
            base.to_string(),
            "query string is not supported".to_string(),
        ));
    }

    let token = if let Some(frag) = fragment {
        if frag.contains('#') {
            return Err(SecurityError::InvalidRemoteUrl(
                base.to_string(),
                "multiple URL fragments are not supported".to_string(),
            ));
        }
        if frag.contains('&') {
            return Err(SecurityError::InvalidRemoteUrl(
                base.to_string(),
                "extra fragment parameters are not supported".to_string(),
            ));
        }
        let Some(encoded_val) = frag.strip_prefix("token=") else {
            return Err(SecurityError::InvalidRemoteUrl(
                base.to_string(),
                "unsupported URL fragment; expected '#token=<secret>'".to_string(),
            ));
        };
        if encoded_val.is_empty() {
            return Err(SecurityError::InvalidRemoteUrl(
                base.to_string(),
                "empty token in URL fragment".to_string(),
            ));
        }
        if encoded_val
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(SecurityError::InvalidRemoteUrl(
                base.to_string(),
                "token fragment must not contain whitespace or control characters".to_string(),
            ));
        }
        let decoded = percent_decode_once_strict(encoded_val)
            .map_err(|msg| SecurityError::InvalidRemoteUrl(base.to_string(), msg.to_string()))?;
        Some(decoded)
    } else {
        None
    };

    let url = normalize_remote_host(base, allow_insecure_http)?;

    if token.is_some() && !url.is_tls && !url.is_loopback {
        return Err(SecurityError::InvalidRemoteUrl(
            base.to_string(),
            "URL '#token=' fragment is not allowed over non-loopback plaintext HTTP".to_string(),
        ));
    }

    Ok((url, token))
}

/// Normalizes a `--remote-host` value and enforces plaintext HTTP protection:
/// - Explicit `https://term.example.com` preserves port 443 (does NOT append `:31577`).
/// - Bare non-loopback `term.example.com` defaults to `https://term.example.com:31577`.
/// - Non-loopback plaintext `http://` / `ws://` is rejected unless `allow_insecure_http` is true.
/// - Loopback hosts (`127.0.0.1`, `localhost`, `[::1]`) allow plaintext HTTP/WS.
pub fn normalize_remote_host(
    raw: &str,
    allow_insecure_http: bool,
) -> Result<NormalizedRemoteUrl, SecurityError> {
    let safe_raw = strip_url_fragment(raw);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SecurityError::InvalidRemoteUrl(
            safe_raw.to_string(),
            "empty host".to_string(),
        ));
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(SecurityError::InvalidRemoteUrl(
            safe_raw.to_string(),
            "contains whitespace or control characters".to_string(),
        ));
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(SecurityError::InvalidRemoteUrl(
            safe_raw.to_string(),
            "query string and fragment are not supported".to_string(),
        ));
    }

    let (explicit_tls, rest) = if let Some((scheme, after)) = trimmed.split_once("://") {
        if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss") {
            (Some(true), after)
        } else if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("ws") {
            (Some(false), after)
        } else {
            return Err(SecurityError::InvalidRemoteUrl(
                safe_raw.to_string(),
                format!("unsupported scheme '{scheme}'"),
            ));
        }
    } else {
        (None, trimmed)
    };

    let (authority, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err(SecurityError::InvalidRemoteUrl(
            safe_raw.to_string(),
            "invalid authority".to_string(),
        ));
    }

    let (host_formatted, host_plain, explicit_port) = parse_remote_authority(authority, safe_raw)?;
    let is_loopback = is_loopback_host(&host_plain);

    let is_tls = match explicit_tls {
        Some(tls) => tls,
        None => !is_loopback,
    };

    if !is_tls && !is_loopback && !allow_insecure_http {
        return Err(SecurityError::InsecureNonLoopbackHttp { host: host_plain });
    }

    let default_port_for_scheme = if is_tls { 443u16 } else { 80u16 };
    let effective_port = match (explicit_tls, explicit_port) {
        (_, Some(p)) => p,
        (Some(_), None) => default_port_for_scheme,
        (None, None) => DEFAULT_REMOTE_PORT,
    };

    let mut base_path = path_raw.trim_end_matches('/').to_string();
    if let Some(stripped) = base_path.strip_suffix("/ws") {
        base_path = stripped.to_string();
    }

    let http_scheme = if is_tls { "https" } else { "http" };
    let ws_scheme = if is_tls { "wss" } else { "ws" };

    let authority_out = if effective_port == default_port_for_scheme {
        host_formatted
    } else {
        format!("{host_formatted}:{effective_port}")
    };

    let http_base = format!("{http_scheme}://{authority_out}{base_path}");
    let ws_url = format!("{ws_scheme}://{authority_out}{base_path}/ws");

    Ok(NormalizedRemoteUrl {
        http_base,
        ws_url,
        is_loopback,
        is_tls,
    })
}

fn parse_remote_authority(
    authority: &str,
    raw: &str,
) -> Result<(String, String, Option<u16>), SecurityError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']').ok_or_else(|| {
            SecurityError::InvalidRemoteUrl(raw.to_string(), "unclosed IPv6 bracket".to_string())
        })?;
        let ipv6_str = &rest[..close];
        let ipv6: Ipv6Addr = ipv6_str.parse().map_err(|_| {
            SecurityError::InvalidRemoteUrl(raw.to_string(), "invalid IPv6 address".to_string())
        })?;
        let after = &rest[close + 1..];
        let port = if after.is_empty() {
            None
        } else {
            let port_str = after.strip_prefix(':').ok_or_else(|| {
                SecurityError::InvalidRemoteUrl(
                    raw.to_string(),
                    "unexpected characters after IPv6 bracket".to_string(),
                )
            })?;
            let p: u16 = port_str.parse().map_err(|_| {
                SecurityError::InvalidRemoteUrl(raw.to_string(), "invalid port".to_string())
            })?;
            if p == 0 {
                return Err(SecurityError::InvalidRemoteUrl(
                    raw.to_string(),
                    "port 0 is invalid".to_string(),
                ));
            }
            Some(p)
        };
        let plain = ipv6.to_string();
        return Ok((format!("[{plain}]"), plain, port));
    }

    // Bare unbracketed IPv6 (e.g. `::1`)
    if authority.bytes().filter(|&b| b == b':').count() > 1 {
        let ipv6: Ipv6Addr = authority.parse().map_err(|_| {
            SecurityError::InvalidRemoteUrl(raw.to_string(), "invalid IPv6 address".to_string())
        })?;
        let plain = ipv6.to_string();
        return Ok((format!("[{plain}]"), plain, None));
    }

    let (host, port) = if let Some((h, p_str)) = authority.split_once(':') {
        let p: u16 = p_str.parse().map_err(|_| {
            SecurityError::InvalidRemoteUrl(raw.to_string(), "invalid port".to_string())
        })?;
        if p == 0 {
            return Err(SecurityError::InvalidRemoteUrl(
                raw.to_string(),
                "port 0 is invalid".to_string(),
            ));
        }
        (h, Some(p))
    } else {
        (authority, None)
    };

    if host.is_empty() {
        return Err(SecurityError::InvalidRemoteUrl(
            raw.to_string(),
            "empty host".to_string(),
        ));
    }

    let lower = host.to_ascii_lowercase();
    Ok((lower.clone(), lower, port))
}
