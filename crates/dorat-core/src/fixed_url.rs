use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

/// Default public ntfy server base URL used to publish signed tunnel announcements.
pub const DEFAULT_NTFY_BASE_URL: &str = "https://ntfy2.com";

/// Default public EMQX MQTT 5.0 TLS broker address used as backup when `ntfy2.com` is unreachable.
///
/// Verified against https://www.emqx.com/zh/mqtt/public-mqtt5-broker (`broker.emqx.io`, TLS port `8883`).
pub const DEFAULT_MQTT_BROKER_TLS_ADDR: &str = "broker.emqx.io:8883";

/// Default public EMQX MQTT 5.0 WebSocket-over-TLS URL used by the LiveCodes browser bootstrap
/// as automatic discovery fallback when `ntfy2.com` is unreachable.
///
/// Verified against https://www.emqx.com/zh/mqtt/public-mqtt5-broker (`wss://broker.emqx.io:8084/mqtt`).
pub const DEFAULT_MQTT_WSS_URL: &str = "wss://broker.emqx.io:8084/mqtt";

/// MQTT topic namespace prefix (`dorat/fixed-url/<topic_id>`).
pub const MQTT_TOPIC_PREFIX: &str = "dorat/fixed-url/";

/// Interval (in seconds) at which the host re-publishes its signed tunnel announcement.
pub const NTFY_REFRESH_INTERVAL_SECS: u64 = 3600;

/// Validity TTL (in seconds) of each signed tunnel announcement.
pub const SIGNED_RECORD_TTL_SECS: u64 = 7200;

/// Schema version for [`SignedTunnelAnnouncement`].
pub const ANNOUNCEMENT_VERSION: u8 = 1;

/// Domain-separation prefix for Ed25519 signatures over tunnel announcements.
pub const ANNOUNCEMENT_DOMAIN: &str = "dorat-fixed-url-v1";

/// Maximum clock skew (in seconds) tolerated when checking `exp` against `now_unix_secs`.
pub const ANNOUNCEMENT_EXP_SKEW_SECS: u64 = 60;

/// Maximum future `ts` clock skew (in seconds) tolerated when verifying announcements.
pub const ANNOUNCEMENT_TS_FUTURE_SKEW_SECS: u64 = 300;

/// Public LiveCodes app URL.
pub const LIVECODES_BASE_URL: &str = "https://livecodes.io";

/// Verified Cloudflare Pages sandbox origin used by `livecodes.io` result iframes
/// (from `live-codes/livecodes` `src/livecodes/services/sandbox.ts`).
pub const LIVECODES_SANDBOX_ORIGIN: &str = "https://livecodes-sandbox.pages.dev";

/// Secondary GitHub Pages sandbox origin used by CI builds of `livecodes`.
pub const LIVECODES_GH_PAGES_SANDBOX_ORIGIN: &str = "https://live-codes.github.io";

/// Prefix for generated ntfy topic identifiers (`dorat-<32 lowercase hex chars>`).
pub const TOPIC_ID_PREFIX: &str = "dorat-";

const TOPIC_RANDOM_BYTES: usize = 16;
const ED25519_SEED_LEN: usize = 32;
const ED25519_PUBLIC_KEY_LEN: usize = 32;
const ED25519_SIGNATURE_LEN: usize = 64;
const MAX_PROVIDER_LEN: usize = 64;

/// Alphabet used by `lz-string`'s `compressToEncodedURIComponent`.
const LZ_KEY_STR_URI_SAFE: &[u8; 65] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-$";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FixedUrlError {
    #[error("random generation failed: {0}")]
    RandomFailure(String),
    #[error("invalid topic_id '{0}': expected 'dorat-' followed by 32 lowercase hex chars")]
    InvalidTopicId(String),
    #[error("invalid Ed25519 seed encoding or length")]
    InvalidSeed,
    #[error("invalid Ed25519 public key encoding or length")]
    InvalidPublicKey,
    #[error("Ed25519 public key does not match seed")]
    PublicKeyMismatch,
    #[error("invalid Ed25519 signature encoding or length")]
    InvalidSignatureEncoding,
    #[error("Ed25519 signature verification failed")]
    SignatureVerificationFailed,
    #[error("unsupported announcement version {0} (expected {ANNOUNCEMENT_VERSION})")]
    UnsupportedVersion(u8),
    #[error("announcement topic mismatch: expected '{expected}', got '{actual}'")]
    TopicMismatch { expected: String, actual: String },
    #[error("invalid tunnel URL '{url}': {reason}")]
    InvalidTunnelUrl { url: String, reason: String },
    #[error("invalid provider '{0}': expected 1..={MAX_PROVIDER_LEN} visible ASCII/UTF-8 chars without whitespace")]
    InvalidProvider(String),
    #[error("announcement expired (exp={exp}, now={now})")]
    Expired { exp: u64, now: u64 },
    #[error("announcement timestamp is invalid or too far in the future (ts={ts}, exp={exp}, now={now})")]
    InvalidTimestamp { ts: u64, exp: u64, now: u64 },
    #[error("invalid ntfy base URL '{0}'")]
    InvalidNtfyBaseUrl(String),
}

/// Persistent per-device identity used to publish signed tunnel endpoint updates to `ntfy2.com`
/// and generate a permanent, secret-free LiveCodes bootstrap URL.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedUrlIdentity {
    /// Random topic identifier (`"dorat-<32 lowercase hex chars>"`).
    pub topic_id: String,
    /// 32-byte Ed25519 seed encoded with `URL_SAFE_NO_PAD` base64.
    pub ed25519_seed_b64: String,
    /// 32-byte Ed25519 public key encoded with `URL_SAFE_NO_PAD` base64.
    pub ed25519_public_key_b64: String,
}

impl fmt::Debug for FixedUrlIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedUrlIdentity")
            .field("topic_id", &self.topic_id)
            .field("ed25519_seed_b64", &"<redacted>")
            .field("ed25519_public_key_b64", &self.ed25519_public_key_b64)
            .finish()
    }
}

/// Signed tunnel endpoint record published to `ntfy2.com` as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedTunnelAnnouncement {
    /// Schema version (always `1`).
    pub v: u8,
    /// Target ntfy topic (`"dorat-<32 lowercase hex chars>"`).
    pub topic: String,
    /// Normalized tunnel HTTPS URL (`"https://<host>:443"`).
    pub url: String,
    /// Tunnel provider identifier (e.g. `"cloudflare"`, `"tunnl.gg"`, `"tunl.online"`, `"localhost.run"`).
    pub provider: String,
    /// Signing Unix timestamp in seconds.
    pub ts: u64,
    /// Expiration Unix timestamp in seconds.
    pub exp: u64,
    /// Ed25519 signature over [`canonical_announcement_payload`], encoded with `URL_SAFE_NO_PAD`.
    pub sig: String,
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable reference to an initialized `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Validates that `topic_id` has the exact format `"dorat-<32 lowercase hex chars>"`.
pub fn is_valid_topic_id(topic_id: &str) -> bool {
    let Some(hex) = topic_id.strip_prefix(TOPIC_ID_PREFIX) else {
        return false;
    };
    hex.len() == TOPIC_RANDOM_BYTES * 2
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_provider(provider: &str) -> bool {
    !provider.is_empty()
        && provider.len() <= MAX_PROVIDER_LEN
        && !provider.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return false;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
    }
    true
}

/// Validates and normalizes a tunnel URL into canonical `"https://<lowercase-host>:443"` form.
///
/// Rejects non-HTTPS schemes, credentials (`user:pass@`), non-root paths, query strings,
/// fragments, whitespace/control chars, explicit non-443 ports, and invalid hostnames.
pub fn normalize_tunnel_https_url(raw: &str) -> Result<String, FixedUrlError> {
    let invalid = |reason: &str| FixedUrlError::InvalidTunnelUrl {
        url: raw.to_string(),
        reason: reason.to_string(),
    };

    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("empty or contains whitespace/control characters"));
    }

    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(invalid("missing scheme separator '://'"));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid("scheme must be https"));
    }

    let authority = if let Some((auth, path)) = rest.split_once('/') {
        if !path.is_empty() {
            return Err(invalid("path must be empty or '/'"));
        }
        auth
    } else {
        rest
    };

    if authority.contains('?') || authority.contains('#') {
        return Err(invalid("query string and fragment are not permitted"));
    }
    if authority.contains('@') {
        return Err(invalid("credentials are not permitted"));
    }
    if authority.contains('[') || authority.contains(']') {
        return Err(invalid("bracketed IPv6 literals are not permitted"));
    }

    let host = match authority.split_once(':') {
        None => authority,
        Some((h, port)) => {
            if port != "443" {
                return Err(invalid("port must be 443 when specified"));
            }
            h
        }
    };

    let host_lower = host.to_ascii_lowercase();
    if !is_valid_hostname(&host_lower) {
        return Err(invalid("invalid hostname"));
    }

    Ok(format!("https://{host_lower}:443"))
}

/// Strips the canonical `:443` suffix from a normalized `"https://<host>:443"` URL to yield
/// a standard browser origin (`"https://<host>"`).
pub fn origin_from_canonical_url(canonical_url: &str) -> String {
    canonical_url
        .strip_suffix(":443")
        .unwrap_or(canonical_url)
        .to_string()
}

/// Validates and trims trailing slashes from an `ntfy` base URL (requiring `https://` or
/// loopback `http://127.0.0.1` / `http://localhost` for local testing).
pub fn normalize_ntfy_base_url(raw: &str) -> Result<String, FixedUrlError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(FixedUrlError::InvalidNtfyBaseUrl(raw.to_string()));
    }
    if trimmed.contains('?') || trimmed.contains('#') || trimmed.contains('@') {
        return Err(FixedUrlError::InvalidNtfyBaseUrl(raw.to_string()));
    }
    let is_https = trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    let is_loopback_http = trimmed.starts_with("http://127.0.0.1:")
        || trimmed == "http://127.0.0.1"
        || trimmed.starts_with("http://localhost:")
        || trimmed == "http://localhost";
    if !is_https && !is_loopback_http {
        return Err(FixedUrlError::InvalidNtfyBaseUrl(raw.to_string()));
    }
    Ok(trimmed.to_string())
}

/// Builds the canonical UTF-8 message signed by Ed25519 for a tunnel announcement.
pub fn canonical_announcement_payload(
    topic: &str,
    url: &str,
    provider: &str,
    ts: u64,
    exp: u64,
) -> String {
    format!("{ANNOUNCEMENT_DOMAIN}\n{topic}\n{url}\n{provider}\n{ts}\n{exp}")
}

impl FixedUrlIdentity {
    /// Generates a fresh cryptographically random `FixedUrlIdentity`.
    pub fn generate() -> Result<Self, FixedUrlError> {
        let mut topic_bytes = [0u8; TOPIC_RANDOM_BYTES];
        getrandom::fill(&mut topic_bytes)
            .map_err(|e| FixedUrlError::RandomFailure(e.to_string()))?;

        let mut topic_id = String::with_capacity(TOPIC_ID_PREFIX.len() + TOPIC_RANDOM_BYTES * 2);
        topic_id.push_str(TOPIC_ID_PREFIX);
        for b in topic_bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut topic_id, "{b:02x}");
        }

        let mut seed = [0u8; ED25519_SEED_LEN];
        getrandom::fill(&mut seed).map_err(|e| FixedUrlError::RandomFailure(e.to_string()))?;
        let keypair = Ed25519KeyPair::from_seed_unchecked(&seed)
            .map_err(|_| FixedUrlError::InvalidSeed);
        let seed_b64 = URL_SAFE_NO_PAD.encode(seed);
        zeroize_bytes(&mut seed);
        let keypair = keypair?;
        let public_key_b64 = URL_SAFE_NO_PAD.encode(keypair.public_key().as_ref());

        Ok(Self {
            topic_id,
            ed25519_seed_b64: seed_b64,
            ed25519_public_key_b64: public_key_b64,
        })
    }

    fn decode_seed(&self) -> Result<[u8; ED25519_SEED_LEN], FixedUrlError> {
        let mut decoded = URL_SAFE_NO_PAD
            .decode(self.ed25519_seed_b64.as_bytes())
            .map_err(|_| FixedUrlError::InvalidSeed)?;
        if decoded.len() != ED25519_SEED_LEN {
            zeroize_bytes(&mut decoded);
            return Err(FixedUrlError::InvalidSeed);
        }
        let mut seed = [0u8; ED25519_SEED_LEN];
        seed.copy_from_slice(&decoded);
        zeroize_bytes(&mut decoded);
        Ok(seed)
    }

    /// Validates `topic_id`, decodes the seed and public key, and verifies in constant time
    /// that the derived public key matches `ed25519_public_key_b64`.
    pub fn validate(&self) -> Result<(), FixedUrlError> {
        if !is_valid_topic_id(&self.topic_id) {
            return Err(FixedUrlError::InvalidTopicId(self.topic_id.clone()));
        }

        let expected_pk = URL_SAFE_NO_PAD
            .decode(self.ed25519_public_key_b64.as_bytes())
            .map_err(|_| FixedUrlError::InvalidPublicKey)?;
        if expected_pk.len() != ED25519_PUBLIC_KEY_LEN {
            return Err(FixedUrlError::InvalidPublicKey);
        }

        let mut seed = self.decode_seed()?;
        let keypair_res = Ed25519KeyPair::from_seed_unchecked(&seed);
        zeroize_bytes(&mut seed);
        let keypair = keypair_res.map_err(|_| FixedUrlError::InvalidSeed)?;

        if !bool::from(keypair.public_key().as_ref().ct_eq(&expected_pk)) {
            return Err(FixedUrlError::PublicKeyMismatch);
        }
        Ok(())
    }

    /// Signs a tunnel endpoint announcement valid for [`SIGNED_RECORD_TTL_SECS`] seconds.
    pub fn sign_announcement(
        &self,
        url: &str,
        provider: &str,
        now_unix_secs: u64,
    ) -> Result<SignedTunnelAnnouncement, FixedUrlError> {
        if !is_valid_topic_id(&self.topic_id) {
            return Err(FixedUrlError::InvalidTopicId(self.topic_id.clone()));
        }
        if !is_valid_provider(provider) {
            return Err(FixedUrlError::InvalidProvider(provider.to_string()));
        }
        let normalized_url = normalize_tunnel_https_url(url)?;
        let exp = now_unix_secs.saturating_add(SIGNED_RECORD_TTL_SECS);
        let payload = canonical_announcement_payload(
            &self.topic_id,
            &normalized_url,
            provider,
            now_unix_secs,
            exp,
        );

        let mut seed = self.decode_seed()?;
        let keypair_res = Ed25519KeyPair::from_seed_unchecked(&seed);
        zeroize_bytes(&mut seed);
        let keypair = keypair_res.map_err(|_| FixedUrlError::InvalidSeed)?;

        let expected_pk = URL_SAFE_NO_PAD
            .decode(self.ed25519_public_key_b64.as_bytes())
            .map_err(|_| FixedUrlError::InvalidPublicKey)?;
        if expected_pk.len() != ED25519_PUBLIC_KEY_LEN
            || !bool::from(keypair.public_key().as_ref().ct_eq(&expected_pk))
        {
            return Err(FixedUrlError::PublicKeyMismatch);
        }

        let sig = keypair.sign(payload.as_bytes());
        Ok(SignedTunnelAnnouncement {
            v: ANNOUNCEMENT_VERSION,
            topic: self.topic_id.clone(),
            url: normalized_url,
            provider: provider.to_string(),
            ts: now_unix_secs,
            exp,
            sig: URL_SAFE_NO_PAD.encode(sig.as_ref()),
        })
    }

    /// Returns the permanent, secret-free LiveCodes bootstrap URL using [`DEFAULT_NTFY_BASE_URL`].
    pub fn livecodes_url(&self) -> String {
        build_livecodes_fixed_url(self)
    }

    /// Returns the `ntfy` publish endpoint URL for this device's topic.
    pub fn ntfy_publish_url(&self, ntfy_base_url: &str) -> Result<String, FixedUrlError> {
        let base = normalize_ntfy_base_url(ntfy_base_url)?;
        Ok(format!("{base}/{}", self.topic_id))
    }

    /// Returns the MQTT 5.0 topic used for backup signed tunnel announcements.
    pub fn mqtt_topic(&self) -> String {
        format!("{MQTT_TOPIC_PREFIX}{}", self.topic_id)
    }
}

impl SignedTunnelAnnouncement {
    /// Returns the canonical UTF-8 payload covered by `self.sig`.
    pub fn canonical_payload(&self) -> String {
        canonical_announcement_payload(&self.topic, &self.url, &self.provider, self.ts, self.exp)
    }
}

/// Verifies an announcement's schema, topic, URL normalization, provider, expiry/clock skew,
/// and Ed25519 signature against `expected_topic` and `expected_public_key_b64`.
///
/// On success, returns the verified normalized URL (`"https://<host>:443"`).
pub fn verify_announcement(
    announcement: &SignedTunnelAnnouncement,
    expected_topic: &str,
    expected_public_key_b64: &str,
    now_unix_secs: u64,
) -> Result<String, FixedUrlError> {
    if announcement.v != ANNOUNCEMENT_VERSION {
        return Err(FixedUrlError::UnsupportedVersion(announcement.v));
    }
    if !is_valid_topic_id(expected_topic) {
        return Err(FixedUrlError::InvalidTopicId(expected_topic.to_string()));
    }
    if announcement.topic != expected_topic {
        return Err(FixedUrlError::TopicMismatch {
            expected: expected_topic.to_string(),
            actual: announcement.topic.clone(),
        });
    }
    if !is_valid_provider(&announcement.provider) {
        return Err(FixedUrlError::InvalidProvider(
            announcement.provider.clone(),
        ));
    }

    let normalized_url = normalize_tunnel_https_url(&announcement.url)?;
    if normalized_url != announcement.url {
        return Err(FixedUrlError::InvalidTunnelUrl {
            url: announcement.url.clone(),
            reason: "URL is not in canonical 'https://<lowercase-host>:443' form".to_string(),
        });
    }

    if announcement.exp < announcement.ts
        || announcement.ts > now_unix_secs.saturating_add(ANNOUNCEMENT_TS_FUTURE_SKEW_SECS)
    {
        return Err(FixedUrlError::InvalidTimestamp {
            ts: announcement.ts,
            exp: announcement.exp,
            now: now_unix_secs,
        });
    }
    if announcement.exp.saturating_add(ANNOUNCEMENT_EXP_SKEW_SECS) < now_unix_secs {
        return Err(FixedUrlError::Expired {
            exp: announcement.exp,
            now: now_unix_secs,
        });
    }

    let pubkey_bytes = URL_SAFE_NO_PAD
        .decode(expected_public_key_b64.as_bytes())
        .map_err(|_| FixedUrlError::InvalidPublicKey)?;
    if pubkey_bytes.len() != ED25519_PUBLIC_KEY_LEN {
        return Err(FixedUrlError::InvalidPublicKey);
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(announcement.sig.as_bytes())
        .map_err(|_| FixedUrlError::InvalidSignatureEncoding)?;
    if sig_bytes.len() != ED25519_SIGNATURE_LEN {
        return Err(FixedUrlError::InvalidSignatureEncoding);
    }

    let payload = announcement.canonical_payload();
    UnparsedPublicKey::new(&ED25519, &pubkey_bytes)
        .verify(payload.as_bytes(), &sig_bytes)
        .map_err(|_| FixedUrlError::SignatureVerificationFailed)?;

    Ok(normalized_url)
}

/// Pure-Rust port of `lz-string`'s `compressToEncodedURIComponent`, operating on UTF-16 code
/// units so output matches JavaScript `lz-string` bit-for-bit across ASCII, CJK, and emoji.
pub fn compress_to_encoded_uri_component(input: &str) -> String {
    use std::collections::{HashMap, HashSet};

    if input.is_empty() {
        return String::new();
    }

    let bits_per_char: u32 = 6;
    let mut dict: HashMap<Vec<u16>, u32> = HashMap::new();
    let mut dict_to_create: HashSet<Vec<u16>> = HashSet::new();
    let mut w: Vec<u16> = Vec::new();
    let mut enlarge_in: u32 = 2;
    let mut dict_size: u32 = 3;
    let mut num_bits: u32 = 2;
    let mut out = String::new();
    let mut data_val: u32 = 0;
    let mut data_pos: u32 = 0;

    let push_bit = |bit: u32, val: &mut u32, pos: &mut u32, out: &mut String| {
        *val = (*val << 1) | (bit & 1);
        if *pos == bits_per_char - 1 {
            *pos = 0;
            out.push(LZ_KEY_STR_URI_SAFE[*val as usize] as char);
            *val = 0;
        } else {
            *pos += 1;
        }
    };

    let write_bits = |mut value: u32, count: u32, val: &mut u32, pos: &mut u32, out: &mut String| {
        for _ in 0..count {
            push_bit(value & 1, val, pos, out);
            value >>= 1;
        }
    };

    let emit_phrase = |w: &[u16],
                       dict: &HashMap<Vec<u16>, u32>,
                       dict_to_create: &mut HashSet<Vec<u16>>,
                       enlarge_in: &mut u32,
                       num_bits: &mut u32,
                       val: &mut u32,
                       pos: &mut u32,
                       out: &mut String| {
        if dict_to_create.contains(w) {
            let code = u32::from(w[0]);
            if code < 256 {
                write_bits(0, *num_bits, val, pos, out);
                write_bits(code, 8, val, pos, out);
            } else {
                write_bits(1, *num_bits, val, pos, out);
                write_bits(code, 16, val, pos, out);
            }
            *enlarge_in -= 1;
            if *enlarge_in == 0 {
                *enlarge_in = 1u32 << *num_bits;
                *num_bits += 1;
            }
            dict_to_create.remove(w);
        } else {
            let code = dict[w];
            write_bits(code, *num_bits, val, pos, out);
        }
        *enlarge_in -= 1;
        if *enlarge_in == 0 {
            *enlarge_in = 1u32 << *num_bits;
            *num_bits += 1;
        }
    };

    for unit in input.encode_utf16() {
        let single = vec![unit];
        if !dict.contains_key(&single) {
            dict.insert(single.clone(), dict_size);
            dict_size += 1;
            dict_to_create.insert(single);
        }

        let mut wc = w.clone();
        wc.push(unit);
        if dict.contains_key(&wc) {
            w = wc;
        } else {
            emit_phrase(
                &w,
                &dict,
                &mut dict_to_create,
                &mut enlarge_in,
                &mut num_bits,
                &mut data_val,
                &mut data_pos,
                &mut out,
            );
            dict.insert(wc, dict_size);
            dict_size += 1;
            w = vec![unit];
        }
    }

    if !w.is_empty() {
        emit_phrase(
            &w,
            &dict,
            &mut dict_to_create,
            &mut enlarge_in,
            &mut num_bits,
            &mut data_val,
            &mut data_pos,
            &mut out,
        );
    }

    // End-of-stream marker (code 2).
    write_bits(2, num_bits, &mut data_val, &mut data_pos, &mut out);

    // Flush the last character.
    loop {
        data_val <<= 1;
        if data_pos == bits_per_char - 1 {
            out.push(LZ_KEY_STR_URI_SAFE[data_val as usize] as char);
            break;
        }
        data_pos += 1;
    }

    out
}

fn escape_json_for_script(value: &str) -> String {
    value
        .replace("</", "<\\/")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

const BOOTSTRAP_CSS: &str = r#"#dorat-boot-root{color-scheme:dark;--bg:#0d1117;--surface:#161b22;--border:#30363d;--fg:#e6edf3;--muted:#8b949e;--accent:#58a6ff;--accent-fg:#0d1117;--danger:#f85149;background:var(--bg);color:var(--fg);font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Inter,Roboto,Helvetica,Arial,sans-serif}*{box-sizing:border-box}html,body{margin:0;padding:0;width:100%;height:100%;background:#0d1117;color:#e6edf3}.boot-wrap{min-height:100vh;display:flex;align-items:center;justify-content:center;padding:20px}.boot-card{width:100%;max-width:380px;background:var(--surface);border:1px solid var(--border);border-radius:14px;padding:24px;box-shadow:0 16px 48px rgba(0,0,0,.38)}.boot-brand{display:flex;align-items:center;gap:10px;margin-bottom:8px}.boot-dot{width:10px;height:10px;border-radius:50%;background:var(--accent);flex:none}.boot-title{margin:0;font-size:18px;font-weight:650;letter-spacing:.2px}.boot-sub{margin:0 0 18px;color:var(--muted);font-size:13px;line-height:1.45}.boot-label{display:block;font-size:12px;color:var(--muted);margin-bottom:6px}.boot-input{width:100%;padding:10px 12px;border-radius:9px;border:1px solid var(--border);background:var(--bg);color:var(--fg);font-size:14px;outline:none}.boot-input:focus{border-color:var(--accent)}.boot-btn{display:block;width:100%;margin-top:12px;padding:10px 14px;border:0;border-radius:9px;background:var(--accent);color:var(--accent-fg);font-size:14px;font-weight:600;text-align:center;text-decoration:none;cursor:pointer}.boot-btn:disabled{opacity:.55;cursor:default}.boot-btn-sec{background:transparent;color:var(--fg);border:1px solid var(--border)}.boot-err{margin:12px 0 0;color:var(--danger);font-size:13px;line-height:1.4}.boot-meta{margin:14px 0 0;font-size:11px;color:var(--muted);word-break:break-all}[hidden]{display:none!important}"#;

const BOOTSTRAP_BODY: &str = r#"<main id="dorat-boot-root" class="boot-wrap"><section class="boot-card" aria-label="Dorat Remote"><div class="boot-brand"><span class="boot-dot" aria-hidden="true"></span><h1 class="boot-title">Dorat Remote</h1></div><p id="dorat-boot-status" class="boot-sub">Discovering host endpoint...</p><form id="dorat-boot-form" hidden><label class="boot-label" for="dorat-boot-pw">Remote Password</label><input id="dorat-boot-pw" class="boot-input" type="password" autocomplete="current-password" placeholder="Enter remote password" required /><button id="dorat-boot-submit" class="boot-btn" type="submit">Connect</button></form><button id="dorat-boot-retry" class="boot-btn boot-btn-sec" type="button" hidden>Retry</button><a id="dorat-boot-open" class="boot-btn" target="_blank" rel="noopener noreferrer" hidden>Open Tunnel Directly</a><p id="dorat-boot-error" class="boot-err" role="alert" hidden></p><p id="dorat-boot-meta" class="boot-meta" hidden></p></section></main>"#;

fn build_bootstrap_js(
    topic_id: &str,
    public_key_b64: &str,
    ntfy_base_url: &str,
    mqtt_wss_url: &str,
) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct BootstrapConfig<'a> {
        topic_id: &'a str,
        public_key_b64: &'a str,
        ntfy_base: &'a str,
        mqtt_wss: &'a str,
    }

    let cfg_json = escape_json_for_script(
        &serde_json::to_string(&BootstrapConfig {
            topic_id,
            public_key_b64,
            ntfy_base: ntfy_base_url,
            mqtt_wss: mqtt_wss_url,
        })
        .expect("serialize bootstrap config"),
    );

    const BOOTSTRAP_JS_TEMPLATE: &str = r##"(function(){
"use strict";
var CFG=__DORAT_CFG_JSON__;
var DOMAIN="dorat-fixed-url-v1";
var MQTT_TOPIC_PREFIX="dorat/fixed-url/";
var EXP_SKEW=300;
var TS_FUTURE_SKEW=900;
var FETCH_TIMEOUT_MS=8000;
var MQTT_TIMEOUT_MS=8000;
var MQTT_RETAIN_WAIT_MS=3000;
var AUTO_POLL_INTERVAL_MS=3000;
var state={origin:null,canonicalUrl:null,provider:null,sessionToken:null,theme:null,hydrated:false};
var cachedPassword=null;
var cachedKey=null;
var webCryptoMode=null;
var pollTimer=null;
var enc=new TextEncoder();
function clearPollTimer(){if(pollTimer!==null){clearTimeout(pollTimer);pollTimer=null;}}
var ui={
  root:document.getElementById("dorat-boot-root"),
  status:document.getElementById("dorat-boot-status"),
  form:document.getElementById("dorat-boot-form"),
  pw:document.getElementById("dorat-boot-pw"),
  submit:document.getElementById("dorat-boot-submit"),
  retry:document.getElementById("dorat-boot-retry"),
  open:document.getElementById("dorat-boot-open"),
  err:document.getElementById("dorat-boot-error"),
  meta:document.getElementById("dorat-boot-meta")
};
function setStatus(t){if(ui.status)ui.status.textContent=t;}
function setError(t){if(!ui.err)return;if(t){ui.err.textContent=t;ui.err.hidden=false;}else{ui.err.textContent="";ui.err.hidden=true;}}
function setMeta(t){if(!ui.meta)return;if(t){ui.meta.textContent=t;ui.meta.hidden=false;}else{ui.meta.textContent="";ui.meta.hidden=true;}}
function setOpenLink(url){if(!ui.open)return;if(url){ui.open.href=url;ui.open.hidden=false;}else{ui.open.hidden=true;if(typeof ui.open.removeAttribute==="function")ui.open.removeAttribute("href");else ui.open.href="";}}
function fetchWithTimeout(url,opts,ms){
  var timeoutMs=ms||FETCH_TIMEOUT_MS;
  if(typeof AbortController!=="function"){
    return fetch(url,opts);
  }
  var ctrl=new AbortController();
  var timer=setTimeout(function(){ctrl.abort();},timeoutMs);
  var merged={};
  if(opts){for(var k in opts){if(Object.prototype.hasOwnProperty.call(opts,k))merged[k]=opts[k];}}
  merged.signal=ctrl.signal;
  return fetch(url,merged).then(function(res){clearTimeout(timer);return res;},function(err){clearTimeout(timer);throw err;});
}
function applyTheme(theme){
  if(!theme||typeof theme!=="object")return;
  state.theme=theme;
  if(ui.root&&ui.root.style){
    var r=ui.root.style;
    if(typeof theme.background==="string")r.setProperty("--bg",theme.background);
    if(typeof theme.foreground==="string")r.setProperty("--fg",theme.foreground);
    if(Array.isArray(theme.palette)&&typeof theme.palette[4]==="string")r.setProperty("--accent",theme.palette[4]);
    if(Array.isArray(theme.palette)&&typeof theme.palette[1]==="string")r.setProperty("--danger",theme.palette[1]);
    if(theme.is_dark===false){
      r.setProperty("--surface","rgba(255,255,255,0.82)");
      r.setProperty("--border","rgba(0,0,0,0.16)");
      r.setProperty("--muted","rgba(0,0,0,0.62)");
      r.setProperty("--accent-fg","#ffffff");
    }else{
      r.setProperty("--surface","rgba(255,255,255,0.05)");
      r.setProperty("--border","rgba(255,255,255,0.14)");
      r.setProperty("--muted","rgba(255,255,255,0.62)");
      r.setProperty("--accent-fg","#0d1117");
    }
  }
  var m=document.querySelector('meta[name="theme-color"]');
  if(m&&typeof theme.background==="string")m.setAttribute("content",theme.background);
}
function b64uDecode(s){
  if(typeof s!=="string"||!/^[A-Za-z0-9_-]+$/.test(s))throw new Error("Invalid base64url");
  var pad=s.length%4;
  if(pad===1)throw new Error("Invalid base64url length");
  var b64=s.replace(/-/g,"+").replace(/_/g,"/")+(pad?"====".slice(pad):"");
  var bin=atob(b64);
  var out=new Uint8Array(bin.length);
  for(var i=0;i<bin.length;i++)out[i]=bin.charCodeAt(i);
  return out;
}
function isValidHost(h){
  if(!h||h.length>253)return false;
  var labels=h.split(".");
  for(var i=0;i<labels.length;i++){
    var lb=labels[i];
    if(!lb||lb.length>63||!/^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(lb))return false;
  }
  return true;
}
function normalizeTunnelUrl(raw){
  if(typeof raw!=="string"||!raw||/[\s\x00-\x1f\x7f]/.test(raw))return null;
  var u;
  try{u=new URL(raw);}catch(_e){return null;}
  if(u.protocol!=="https:"||u.username||u.password||u.search||u.hash)return null;
  if(u.pathname&&u.pathname!=="/")return null;
  if(u.port&&u.port!=="443")return null;
  var host=u.hostname.toLowerCase();
  if(!isValidHost(host))return null;
  var canonical="https://"+host+":443";
  if(raw!==canonical)return null;
  return{canonical:canonical,origin:"https://"+host};
}
function leToBig(bytes){
  var x=0n;
  for(var i=bytes.length-1;i>=0;i--)x=(x<<8n)|BigInt(bytes[i]);
  return x;
}
function mod(a,m){var r=a%m;return r>=0n?r:r+m;}
function modPow(b,e,m){
  var r=1n;b=mod(b,m);
  while(e>0n){if(e&1n)r=(r*b)%m;b=(b*b)%m;e>>=1n;}
  return r;
}
var ED_P=(1n<<255n)-19n;
var ED_L=(1n<<252n)+27742317777372353535851937790883648493n;
var ED_D=mod(-121665n*modPow(121666n,ED_P-2n,ED_P),ED_P);
var ED_D2=mod(2n*ED_D,ED_P);
var ED_SQRT_M1=modPow(2n,(ED_P-1n)/4n,ED_P);
function edAdd(P,Q){
  var A=mod((P[1]-P[0])*(Q[1]-Q[0]),ED_P);
  var B=mod((P[1]+P[0])*(Q[1]+Q[0]),ED_P);
  var C=mod(P[3]*ED_D2*Q[3],ED_P);
  var D=mod(2n*P[2]*Q[2],ED_P);
  var E=mod(B-A,ED_P),F=mod(D-C,ED_P),G=mod(D+C,ED_P),H=mod(B+A,ED_P);
  return[mod(E*F,ED_P),mod(G*H,ED_P),mod(F*G,ED_P),mod(E*H,ED_P)];
}
function edMul(s,P){
  var R=[0n,1n,1n,0n],Q=P;
  while(s>0n){if(s&1n)R=edAdd(R,Q);Q=edAdd(Q,Q);s>>=1n;}
  return R;
}
function edDecode(bytes){
  if(bytes.length!==32)return null;
  var copy=new Uint8Array(bytes);
  var sign=(copy[31]>>7)&1;
  copy[31]&=0x7f;
  var y=leToBig(copy);
  if(y>=ED_P)return null;
  var y2=mod(y*y,ED_P);
  var u=mod(y2-1n,ED_P);
  var v=mod(ED_D*y2+1n,ED_P);
  var v3=mod(v*v*v,ED_P);
  var v7=mod(v3*v3*v,ED_P);
  var x=mod(u*v3*modPow(u*v7,(ED_P-5n)/8n,ED_P),ED_P);
  var chk=mod(v*x*x,ED_P);
  if(chk!==u){
    if(chk!==mod(-u,ED_P))return null;
    x=mod(x*ED_SQRT_M1,ED_P);
  }
  if(x===0n&&sign===1)return null;
  if(Number(x&1n)!==sign)x=mod(-x,ED_P);
  return[x,y,1n,mod(x*y,ED_P)];
}
var ED_BX=15112221349535400772501151409588531511454012693041857206046113283949847762202n;
var ED_BY=46316835694926478169428394003475163141307993866256225615783033603165251855960n;
var ED_BASE=[ED_BX,ED_BY,1n,mod(ED_BX*ED_BY,ED_P)];
async function sha512(data){
  if(typeof crypto!=="undefined"&&crypto.subtle&&typeof crypto.subtle.digest==="function"){
    return new Uint8Array(await crypto.subtle.digest("SHA-512",data));
  }
  throw new Error("SHA-512 unavailable");
}
async function ed25519VerifyFallback(pkBytes,msgBytes,sigBytes){
  if(pkBytes.length!==32||sigBytes.length!==64)return false;
  var rBytes=sigBytes.slice(0,32);
  var s=leToBig(sigBytes.slice(32,64));
  if(s>=ED_L)return false;
  var A=edDecode(pkBytes);
  var R=edDecode(rBytes);
  if(!A||!R)return false;
  var combined=new Uint8Array(64+msgBytes.length);
  combined.set(rBytes,0);
  combined.set(pkBytes,32);
  combined.set(msgBytes,64);
  var h=await sha512(combined);
  var k=mod(leToBig(h),ED_L);
  var lhs=edMul(s,ED_BASE);
  var rhs=edAdd(R,edMul(k,A));
  return mod(lhs[0]*rhs[2],ED_P)===mod(rhs[0]*lhs[2],ED_P)&&mod(lhs[1]*rhs[2],ED_P)===mod(rhs[1]*lhs[2],ED_P);
}
async function verifyEd25519(pkBytes,msgBytes,sigBytes){
  if(webCryptoMode!==false&&typeof crypto!=="undefined"&&crypto.subtle){
    try{
      if(!cachedKey){
        cachedKey=await crypto.subtle.importKey("raw",pkBytes,{name:"Ed25519"},false,["verify"]);
      }
      var ok=await crypto.subtle.verify({name:"Ed25519"},cachedKey,sigBytes,msgBytes);
      webCryptoMode=true;
      return ok;
    }catch(_e){
      webCryptoMode=false;
    }
  }
  return ed25519VerifyFallback(pkBytes,msgBytes,sigBytes);
}
function decodeUtf8(bytes){
  if(typeof TextDecoder==="function")return new TextDecoder().decode(bytes);
  var out="";for(var i=0;i<bytes.length;i++)out+=String.fromCharCode(bytes[i]);
  return out;
}
function formatRejectDetail(msgCount,rejected){
  var parts=[];
  if(rejected.json)parts.push("json="+rejected.json);
  if(rejected.schema)parts.push("schema="+rejected.schema);
  if(rejected.time)parts.push("time="+rejected.time);
  if(rejected.url)parts.push("url="+rejected.url);
  if(rejected.sig)parts.push("sig="+rejected.sig);
  return "messages="+msgCount+(parts.length?", rejected: "+parts.join(", "):"");
}
async function verifyAnnouncementJson(rawJson,pkBytes,nowSec,best,rejected){
  var ann;
  try{ann=JSON.parse(rawJson);}catch(_e){rejected.json++;return{best:best,ok:false};}
  if(!ann||ann.v!==1||ann.topic!==CFG.topicId){rejected.schema++;return{best:best,ok:false};}
  if(typeof ann.provider!=="string"||!ann.provider||ann.provider.length>64||/[\s\x00-\x1f\x7f]/.test(ann.provider)){rejected.schema++;return{best:best,ok:false};}
  if(!Number.isSafeInteger(ann.ts)||!Number.isSafeInteger(ann.exp)||ann.ts<0||ann.exp<ann.ts){rejected.schema++;return{best:best,ok:false};}
  if(ann.exp<nowSec-EXP_SKEW||ann.ts>nowSec+TS_FUTURE_SKEW){rejected.time++;return{best:best,ok:false};}
  var norm=normalizeTunnelUrl(ann.url);
  if(!norm){rejected.url++;return{best:best,ok:false};}
  var sigBytes;
  try{sigBytes=b64uDecode(ann.sig);}catch(_e){rejected.sig++;return{best:best,ok:false};}
  if(sigBytes.length!==64){rejected.sig++;return{best:best,ok:false};}
  if(best&&(ann.ts<best.ts||(ann.ts===best.ts&&ann.exp<=best.exp)))return{best:best,ok:false};
  var canonicalMsg=DOMAIN+"\n"+ann.topic+"\n"+norm.canonical+"\n"+ann.provider+"\n"+ann.ts+"\n"+ann.exp;
  var valid=false;
  try{valid=await verifyEd25519(pkBytes,enc.encode(canonicalMsg),sigBytes);}catch(_e){valid=false;}
  if(valid){
    return{best:{origin:norm.origin,canonical:norm.canonical,provider:ann.provider,ts:ann.ts,exp:ann.exp},ok:true};
  }
  rejected.sig++;
  return{best:best,ok:false};
}
function mqttVarint(n){
  var out=[];
  do{var b=n&0x7f;n>>>=7;if(n>0)b|=0x80;out.push(b);}while(n>0);
  return out;
}
function mqttReadVarint(buf,off){
  var mul=1,val=0,i=off;
  for(var n=0;n<4;n++){
    if(i>=buf.length)return null;
    var b=buf[i++];
    val+=(b&0x7f)*mul;
    if((b&0x80)===0)return{val:val,next:i};
    mul*=128;
  }
  return{err:true};
}
function mqttStr(s){
  var b=enc.encode(s);
  var out=new Uint8Array(2+b.length);
  out[0]=(b.length>>8)&255;out[1]=b.length&255;out.set(b,2);
  return out;
}
function mqttConcat(parts){
  var total=0;
  for(var i=0;i<parts.length;i++)total+=parts[i].length;
  var out=new Uint8Array(total),off=0;
  for(var j=0;j<parts.length;j++){out.set(parts[j],off);off+=parts[j].length;}
  return out;
}
function mqttPacket(head,body){
  return mqttConcat([new Uint8Array([head]),new Uint8Array(mqttVarint(body.length)),body]);
}
function randomHex8(){
  if(typeof crypto!=="undefined"&&typeof crypto.getRandomValues==="function"){
    var b=new Uint8Array(4);crypto.getRandomValues(b);
    var s="";for(var i=0;i<4;i++)s+=(b[i]<16?"0":"")+b[i].toString(16);
    return s;
  }
  return Math.floor(Math.random()*0xffffffff).toString(16);
}
function discoverFromMqtt(pkBytes,nowSec){
  return new Promise(function(resolve,reject){
    var hostLabel=CFG.mqttWss;
    try{hostLabel=new URL(CFG.mqttWss).host||hostLabel;}catch(_e){}
    var ws=null,settled=false,subackDone=false,retainTimedOut=false,pendingVerify=0,msgCount=0;
    var best=null,rejected={json:0,schema:0,time:0,url:0,sig:0};
    var rxBuf=new Uint8Array(0);
    var retainTimer=null;
    var overallTimer=null;
    function cleanup(){
      if(overallTimer!==null){clearTimeout(overallTimer);overallTimer=null;}
      if(retainTimer!==null){clearTimeout(retainTimer);retainTimer=null;}
    }
    function closeWs(){
      if(!ws)return;
      try{if(ws.readyState===1)ws.send(new Uint8Array([0xe0,0x00]));}catch(_e){}
      try{ws.close(1000);}catch(_e){}
    }
    function finishOk(ep){
      if(settled)return;settled=true;cleanup();closeWs();resolve(ep);
    }
    function finishErr(err){
      if(settled)return;settled=true;cleanup();closeWs();reject(err);
    }
    function finishNoEp(){
      var err=new Error("No valid signed tunnel endpoint on MQTT ("+formatRejectDetail(msgCount,rejected)+").");
      err.code="NO_ENDPOINT";
      finishErr(err);
    }
    overallTimer=setTimeout(function(){
      if(best)finishOk(best);
      else if(subackDone&&pendingVerify===0)finishNoEp();
      else finishErr(new Error("MQTT discovery timed out ("+hostLabel+")"));
    },MQTT_TIMEOUT_MS);
    try{
      ws=new WebSocket(CFG.mqttWss,["mqtt"]);
      ws.binaryType="arraybuffer";
    }catch(err){
      finishErr(new Error("MQTT connect failed ("+hostLabel+"): "+(err&&err.message?err.message:String(err))));
      return;
    }
    function handleBytes(chunk){
      if(settled||!chunk||!chunk.length)return;
      rxBuf=mqttConcat([rxBuf,chunk]);
      while(rxBuf.length>=2&&!settled){
        var head=rxBuf[0];
        var pktType=head>>4;
        var flags=head&0x0f;
        var rv=mqttReadVarint(rxBuf,1);
        if(!rv)break;
        if(rv.err){finishErr(new Error("MQTT malformed packet ("+hostLabel+")"));return;}
        var end=rv.next+rv.val;
        if(rxBuf.length<end)break;
        var body=rxBuf.subarray(rv.next,end);
        rxBuf=rxBuf.subarray(end);
        if(pktType===2){
          if(body.length<2||body[1]!==0){
            finishErr(new Error("MQTT CONNACK rejected ("+hostLabel+", rc="+(body.length>=2?body[1]:-1)+")"));
            return;
          }
          var topicFilter=MQTT_TOPIC_PREFIX+CFG.topicId;
          var subBody=mqttConcat([new Uint8Array([0,1,0]),mqttStr(topicFilter),new Uint8Array([0])]);
          try{ws.send(mqttPacket(0x82,subBody));}catch(e){
            finishErr(new Error("MQTT subscribe failed ("+hostLabel+"): "+(e&&e.message?e.message:String(e))));
            return;
          }
        }else if(pktType===9){
          if(body.length<3){finishErr(new Error("MQTT malformed SUBACK ("+hostLabel+")"));return;}
          var sp=mqttReadVarint(body,2);
          if(!sp||sp.err||sp.next+sp.val>=body.length){finishErr(new Error("MQTT malformed SUBACK ("+hostLabel+")"));return;}
          var rc=body[sp.next+sp.val];
          if(rc>=0x80){finishErr(new Error("MQTT SUBSCRIBE rejected ("+hostLabel+", rc="+rc+")"));return;}
          subackDone=true;
          var reqBody=mqttConcat([mqttStr(MQTT_TOPIC_PREFIX+CFG.topicId+"/req"),new Uint8Array([0,0x3f])]);
          try{ws.send(mqttPacket(0x30,reqBody));}catch(_e){}
          if(retainTimer===null){
            retainTimer=setTimeout(function(){
              retainTimedOut=true;
              if(pendingVerify===0){
                if(best)finishOk(best);
                else finishNoEp();
              }
            },MQTT_RETAIN_WAIT_MS);
          }
        }else if(pktType===3){
          if(body.length<2)continue;
          var tlen=(body[0]<<8)|body[1];
          var pos=2+tlen;
          if(pos>body.length)continue;
          var qos=(flags>>1)&3;
          if(qos>0)pos+=2;
          if(pos>=body.length)continue;
          var pp=mqttReadVarint(body,pos);
          if(!pp||pp.err)continue;
          var payloadStart=pp.next+pp.val;
          if(payloadStart>body.length)continue;
          var payloadStr=decodeUtf8(body.subarray(payloadStart));
          if(!payloadStr)continue;
          msgCount++;
          pendingVerify++;
          (function(raw){
            verifyAnnouncementJson(raw,pkBytes,nowSec,best,rejected).then(function(res){
              pendingVerify--;
              if(settled)return;
              if(res.ok){
                best=res.best;
                finishOk(best);
              }else if(subackDone&&retainTimedOut&&pendingVerify===0){
                if(best)finishOk(best);
                else finishNoEp();
              }
            },function(){
              pendingVerify--;
              if(!settled&&subackDone&&retainTimedOut&&pendingVerify===0){
                if(best)finishOk(best);
                else finishNoEp();
              }
            });
          })(payloadStr);
        }else if(pktType===14){
          if(best)finishOk(best);
          else if(subackDone&&pendingVerify===0)finishNoEp();
          else finishErr(new Error("MQTT broker disconnected ("+hostLabel+")"));
          return;
        }
      }
    }
    ws.onopen=function(){
      if(settled)return;
      var cid="dorat-web-"+randomHex8();
      var connBody=mqttConcat([mqttStr("MQTT"),new Uint8Array([5,0x02,0,30,0]),mqttStr(cid)]);
      try{ws.send(mqttPacket(0x10,connBody));}catch(e){
        finishErr(new Error("MQTT CONNECT send failed ("+hostLabel+"): "+(e&&e.message?e.message:String(e))));
      }
    };
    ws.onmessage=function(ev){
      if(settled||!ev)return;
      var d=ev.data;
      if(d instanceof ArrayBuffer){handleBytes(new Uint8Array(d));}
      else if(ArrayBuffer.isView(d)){handleBytes(new Uint8Array(d.buffer,d.byteOffset,d.byteLength));}
      else if(d&&typeof d.arrayBuffer==="function"){
        d.arrayBuffer().then(function(ab){handleBytes(new Uint8Array(ab));},function(){});
      }
    };
    ws.onerror=function(){
      if(best)finishOk(best);
      else finishErr(new Error("MQTT WebSocket error ("+hostLabel+")"));
    };
    ws.onclose=function(ev){
      if(settled)return;
      if(best)finishOk(best);
      else if(subackDone&&pendingVerify===0)finishNoEp();
      else finishErr(new Error("MQTT connection closed ("+hostLabel+", code="+(ev?ev.code:0)+")"));
    };
  });
}
async function discoverFromNtfy(pkBytes,nowSec){
  var pollUrl=CFG.ntfyBase.replace(/\/+$/,"")+"/"+encodeURIComponent(CFG.topicId)+"/json?poll=1&since=12h";
  var res;
  try{
    res=await fetchWithTimeout(pollUrl,{cache:"no-store",mode:"cors"});
  }catch(fetchErr){
    var hostLabel=CFG.ntfyBase;
    try{hostLabel=new URL(CFG.ntfyBase).host||hostLabel;}catch(_e){}
    var msg=fetchErr&&fetchErr.message?fetchErr.message:String(fetchErr);
    throw new Error("Discovery fetch failed ("+hostLabel+"): "+msg);
  }
  if(!res.ok)throw new Error("ntfy poll failed (HTTP "+res.status+")");
  var text=await res.text();
  var lines=text.split(/\r?\n/);
  var best=null;
  var msgCount=0;
  var rejected={json:0,schema:0,time:0,url:0,sig:0};
  for(var i=0;i<lines.length;i++){
    var ln=lines[i].trim();
    if(!ln)continue;
    var evt;
    try{evt=JSON.parse(ln);}catch(_e){continue;}
    if(!evt||evt.event!=="message"||typeof evt.message!=="string")continue;
    msgCount++;
    var check=await verifyAnnouncementJson(evt.message,pkBytes,nowSec,best,rejected);
    best=check.best;
  }
  if(!best){
    var noEpErr=new Error("No valid signed tunnel endpoint found ("+formatRejectDetail(msgCount,rejected)+"). Ensure Dorat Remote Access is running.");
    noEpErr.code="NO_ENDPOINT";
    throw noEpErr;
  }
  return best;
}
async function discoverEndpoint(){
  var pkBytes;
  try{pkBytes=b64uDecode(CFG.publicKeyB64);}catch(_e){
    var badPkErr=new Error("Invalid embedded public key");
    badPkErr.code="FATAL_CONFIG";
    throw badPkErr;
  }
  if(pkBytes.length!==32){
    var badLenErr=new Error("Invalid embedded public key");
    badLenErr.code="FATAL_CONFIG";
    throw badLenErr;
  }
  var nowSec=Math.floor(Date.now()/1000);
  var ntfyErr=null;
  try{
    return await discoverFromNtfy(pkBytes,nowSec);
  }catch(err){
    ntfyErr=err;
  }
  if(CFG.mqttWss&&typeof WebSocket==="function"){
    try{
      return await discoverFromMqtt(pkBytes,nowSec);
    }catch(mqttErr){
      if(ntfyErr&&ntfyErr.code==="NO_ENDPOINT"&&mqttErr&&mqttErr.code==="NO_ENDPOINT"){
        throw ntfyErr;
      }
      var m1=ntfyErr&&ntfyErr.message?ntfyErr.message:String(ntfyErr);
      var m2=mqttErr&&mqttErr.message?mqttErr.message:String(mqttErr);
      throw new Error(m1+"; MQTT backup failed: "+m2);
    }
  }
  throw ntfyErr;
}
async function fetchStatus(origin){
  var res;
  try{
    res=await fetchWithTimeout(origin+"/_remote/status",{cache:"no-store",mode:"cors"});
  }catch(fetchErr){
    var msg=fetchErr&&fetchErr.message?fetchErr.message:String(fetchErr);
    var hint=/\.tunnl\.gg$/i.test(origin)?" (tunnl.gg browser warning blocks cross-origin requests; open the tunnel directly or upgrade Dorat host)":"";
    var e=new Error("Tunnel host unreachable ("+origin+"): "+msg+hint);
    e.code="TUNNEL_UNREACHABLE";
    e.tunnelOrigin=origin;
    throw e;
  }
  if(!res.ok)throw new Error("Host status failed (HTTP "+res.status+")");
  var data=await res.json();
  if(data&&data.theme)applyTheme(data.theme);
  return data;
}
async function login(origin,password){
  var res=await fetchWithTimeout(origin+"/_remote/login",{
    method:"POST",
    mode:"cors",
    credentials:"omit",
    headers:{"Content-Type":"application/json","X-Dorat-Bootstrap":"1"},
    body:JSON.stringify({password:password})
  });
  if(res.status===401){
    cachedPassword=null;
    state.sessionToken=null;
    var e=new Error("Invalid remote password.");
    e.code="AUTH_INVALID";
    e.status=401;
    e.authError=true;
    throw e;
  }
  if(res.status===429){
    var retryAfter=res.headers.get("Retry-After")||"60";
    throw new Error("Too many attempts. Try again in "+retryAfter+"s.");
  }
  if(!res.ok)throw new Error("Login failed (HTTP "+res.status+")");
  var data=await res.json();
  if(!data||!data.ok||typeof data.session_token!=="string"||!data.session_token){
    throw new Error("Server returned an invalid session response.");
  }
  cachedPassword=password;
  state.sessionToken=data.session_token;
  return state.sessionToken;
}
function buildWsUrl(origin){
  var wsOrigin=origin.replace(/^https:/i,"wss:");
  return wsOrigin+"/ws";
}
function probeWss(origin,token){
  return new Promise(function(resolve,reject){
    var done=false;
    var ws;
    var timer=setTimeout(function(){
      if(done)return;done=true;
      try{if(ws)ws.close();}catch(_e){}
      reject(new Error("WebSocket probe timed out."));
    },5000);
    try{
      ws=new WebSocket(buildWsUrl(origin),["dorat.v1","dorat.token."+token]);
    }catch(err){
      clearTimeout(timer);done=true;reject(err);return;
    }
    ws.onopen=function(){
      if(done)return;done=true;clearTimeout(timer);
      try{ws.close(1000,"probe");}catch(_e){}
      resolve();
    };
    ws.onerror=function(){
      if(done)return;done=true;clearTimeout(timer);
      reject(new Error("WebSocket connection failed."));
    };
    ws.onclose=function(ev){
      if(done)return;done=true;clearTimeout(timer);
      if(ev&&ev.code===1000)resolve();
      else reject(new Error("WebSocket closed before open ("+(ev?ev.code:0)+")."));
    };
  });
}
function absUrl(raw,origin){
  try{return new URL(raw,origin+"/").href;}catch(_e){return raw;}
}
async function hydrateApp(origin){
  var res=await fetch(origin+"/index.html",{cache:"no-store",mode:"cors"});
  if(!res.ok)throw new Error("Failed to load Dorat web app (HTTP "+res.status+")");
  var html=await res.text();
  var doc=new DOMParser().parseFromString(html,"text/html");
  var docTheme=doc.documentElement&&doc.documentElement.getAttribute?doc.documentElement.getAttribute("data-theme"):null;
  if(!docTheme)docTheme=(state.theme&&state.theme.is_dark===false)?"light":"dark";
  if(document.documentElement&&document.documentElement.setAttribute){
    document.documentElement.setAttribute("data-theme",docTheme);
  }
  var stylePromises=[];
  var headNodes=Array.prototype.slice.call(doc.head.children);
  for(var i=0;i<headNodes.length;i++){
    var node=headNodes[i];
    var tag=node.tagName.toLowerCase();
    if(tag==="base")continue;
    if(tag==="title"){document.title=node.textContent||"dorat";continue;}
    if(tag==="link"){
      var link=document.createElement("link");
      for(var a=0;a<node.attributes.length;a++){
        var at=node.attributes[a];
        if(at.name==="href")link.setAttribute("href",absUrl(at.value,origin));
        else link.setAttribute(at.name,at.value);
      }
      if((link.getAttribute("rel")||"").toLowerCase()==="stylesheet"){
        link.crossOrigin="anonymous";
        stylePromises.push(new Promise(function(r){link.onload=r;link.onerror=r;}));
      }
      document.head.appendChild(link);
      continue;
    }
    if(tag==="meta"){
      var metaId=node.getAttribute("id");
      var name=node.getAttribute("name");
      var existing=null;
      if(metaId)existing=document.getElementById(metaId);
      if(!existing&&name)existing=document.head.querySelector('meta[name="'+name+'"]');
      if(existing){
        if(metaId)existing.setAttribute("id",metaId);
        existing.setAttribute("content",node.getAttribute("content")||"");
        continue;
      }
      document.head.appendChild(document.importNode(node,true));
      continue;
    }
    if(tag==="style"){
      document.head.appendChild(document.importNode(node,true));
    }
  }
  if(stylePromises.length){
    await Promise.race([Promise.all(stylePromises),new Promise(function(r){setTimeout(r,2500);})]);
  }
  var liveBootStyle=document.getElementById("__livecodes_styles__");
  if(liveBootStyle)liveBootStyle.remove();
  var standaloneBootStyle=document.getElementById("__dorat_boot_style__");
  if(standaloneBootStyle)standaloneBootStyle.remove();
  var bodyClone=doc.body.cloneNode(true);
  var scripts=Array.prototype.slice.call(bodyClone.querySelectorAll("script"));
  for(var s=0;s<scripts.length;s++)scripts[s].remove();
  var relEls=bodyClone.querySelectorAll("[src],[href],[xlink\\:href]");
  for(var rIdx=0;rIdx<relEls.length;rIdx++){
    var el=relEls[rIdx];
    ["src","href","xlink:href"].forEach(function(attr){
      var v=el.getAttribute(attr);
      if(v&&!/^(https?:|data:|blob:|#|mailto:)/i.test(v)){
        el.setAttribute(attr,absUrl(v,origin));
      }
    });
  }
  document.body.className=doc.body.className||"";
  document.body.innerHTML=bodyClone.innerHTML;
  state.hydrated=true;
  for(var j=0;j<scripts.length;j++){
    var old=scripts[j];
    var sc=document.createElement("script");
    for(var k=0;k<old.attributes.length;k++){
      var attr=old.attributes[k];
      if(attr.name==="src")sc.setAttribute("src",absUrl(attr.value,origin));
      else sc.setAttribute(attr.name,attr.value);
    }
    if(old.getAttribute("src")&&!sc.crossOrigin)sc.crossOrigin="anonymous";
    if(!old.getAttribute("src"))sc.textContent=old.textContent||"";
    sc.async=false;
    document.body.appendChild(sc);
  }
}
async function resolveEndpoint(opts){
  var force=!!(opts&&opts.forceRefresh);
  var isReconnect=!!(opts&&opts.isReconnect);
  var pw=(opts&&typeof opts.password==="string")?opts.password:cachedPassword;
  var prevOrigin=state.origin;
  var discovered=false;
  if(force||isReconnect||!state.origin){
    try{
      var ep=await discoverEndpoint();
      discovered=true;
      state.origin=ep.origin;
      state.canonicalUrl=ep.canonical;
      state.provider=ep.provider;
      if(ep.origin!==prevOrigin)state.sessionToken=null;
    }catch(discErr){
      if(force||!state.origin)throw discErr;
    }
  }
  try{
    await fetchStatus(state.origin);
  }catch(statusErr){
    if(!force&&!discovered){
      var retryEp=await discoverEndpoint();
      state.origin=retryEp.origin;
      state.canonicalUrl=retryEp.canonical;
      state.provider=retryEp.provider;
      if(retryEp.origin!==prevOrigin)state.sessionToken=null;
      await fetchStatus(state.origin);
    }else{
      throw statusErr;
    }
  }
  if(!state.sessionToken){
    if(!pw){
      var authErr=new Error("Password required.");
      authErr.status=401;
      authErr.authError=true;
      throw authErr;
    }
    await login(state.origin,pw);
  }
  return{
    apiBase:state.origin,
    wsUrl:buildWsUrl(state.origin),
    sessionToken:state.sessionToken,
    theme:state.theme
  };
}
var bootstrap={
  getSessionToken:function(){return state.sessionToken;},
  setSessionToken:function(t){state.sessionToken=(typeof t==="string"&&t)?t:null;},
  setPassword:function(pw){cachedPassword=(typeof pw==="string"&&pw)?pw:null;},
  getTheme:function(){return state.theme;},
  clearCredentials:function(){cachedPassword=null;state.sessionToken=null;},
  resolveEndpoint:resolveEndpoint
};
Object.defineProperty(bootstrap,"apiBase",{get:function(){return state.origin;},enumerable:true});
Object.defineProperty(bootstrap,"sessionToken",{get:function(){return state.sessionToken;},enumerable:true});
window.__DORAT_BOOTSTRAP__=bootstrap;
async function initDiscovery(opts){
  var background=!!(opts&&opts.background);
  clearPollTimer();
  if(state.hydrated)return;
  if(!background){
    setError("");
    setOpenLink("");
    ui.retry.hidden=true;
    ui.form.hidden=true;
    setStatus("Discovering host endpoint...");
  }
  try{
    var ep=await discoverEndpoint();
    if(state.hydrated)return;
    state.origin=ep.origin;
    state.canonicalUrl=ep.canonical;
    state.provider=ep.provider;
    setMeta(ep.provider+" · "+ep.origin);
    setStatus("Checking host status...");
    await fetchStatus(ep.origin);
    setError("");
    setOpenLink("");
    ui.retry.hidden=true;
    setStatus("Enter your remote password to connect.");
    ui.form.hidden=false;
    ui.pw.focus();
  }catch(err){
    if(state.hydrated)return;
    state.origin=null;
    state.canonicalUrl=null;
    state.provider=null;
    ui.retry.hidden=false;
    setOpenLink(err&&err.code==="TUNNEL_UNREACHABLE"&&err.tunnelOrigin?err.tunnelOrigin:"");
    setError(err&&err.message?err.message:String(err));
    if(err&&err.code==="FATAL_CONFIG"){
      setStatus("Could not reach Dorat host.");
    }else if(err&&err.code==="NO_ENDPOINT"){
      setStatus("Waiting for Dorat host to publish tunnel endpoint...");
      pollTimer=setTimeout(function(){pollTimer=null;initDiscovery({background:true});},AUTO_POLL_INTERVAL_MS);
    }else{
      setStatus("Waiting for Dorat host to become reachable...");
      pollTimer=setTimeout(function(){pollTimer=null;initDiscovery({background:true});},AUTO_POLL_INTERVAL_MS);
    }
  }
}
if(ui.retry)ui.retry.addEventListener("click",function(){initDiscovery();});
if(ui.form)ui.form.addEventListener("submit",async function(ev){
  ev.preventDefault();
  clearPollTimer();
  var pw=ui.pw.value;
  if(!pw)return;
  ui.submit.disabled=true;
  setError("");
  setStatus("Signing in...");
  try{
    if(!state.origin){
      var ep=await discoverEndpoint();
      state.origin=ep.origin;
      state.canonicalUrl=ep.canonical;
      state.provider=ep.provider;
      await fetchStatus(ep.origin);
    }
    var tok=await login(state.origin,pw);
    setStatus("Verifying WebSocket...");
    await probeWss(state.origin,tok);
    setStatus("Launching terminal...");
    await hydrateApp(state.origin);
  }catch(err){
    ui.submit.disabled=false;
    if(err&&err.code==="AUTH_INVALID"){
      ui.pw.value="";
      ui.pw.focus();
      setStatus("Enter your remote password to connect.");
    }else{
      setStatus("Connection failed.");
      ui.retry.hidden=false;
    }
    setError(err&&err.message?err.message:String(err));
  }
});
initDiscovery();
})();"##;

    BOOTSTRAP_JS_TEMPLATE.replace("__DORAT_CFG_JSON__", &cfg_json)
}

/// Builds a complete standalone bootstrap HTML document embedding ONLY non-secret discovery
/// parameters (`topicId`, `publicKeyB64`, `ntfyBase`, `mqttWss`).
pub fn build_fixed_bootstrap_html(
    topic_id: &str,
    public_key_b64: &str,
    ntfy_base_url: &str,
) -> String {
    let js = build_bootstrap_js(topic_id, public_key_b64, ntfy_base_url, DEFAULT_MQTT_WSS_URL);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"UTF-8\" /><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover\" /><meta name=\"color-scheme\" content=\"dark light\" /><meta name=\"theme-color\" content=\"#0d1117\" /><title>Dorat Remote</title><style id=\"__dorat_boot_style__\">{BOOTSTRAP_CSS}</style></head><body>{BOOTSTRAP_BODY}<script>{js}</script></body></html>"
    )
}

#[derive(Serialize)]
struct LiveCodesEditor {
    language: &'static str,
    content: String,
}

#[derive(Serialize)]
struct LiveCodesTools {
    enabled: [&'static str; 0],
    active: &'static str,
    status: &'static str,
}

#[derive(Serialize)]
struct LiveCodesConfig {
    title: &'static str,
    mode: &'static str,
    view: &'static str,
    theme: &'static str,
    tools: LiveCodesTools,
    head: &'static str,
    markup: LiveCodesEditor,
    style: LiveCodesEditor,
    script: LiveCodesEditor,
}

/// Builds the permanent, secret-free LiveCodes URL for `identity` using [`DEFAULT_NTFY_BASE_URL`].
///
/// Uses `https://livecodes.io/?mode=result#code/<LZString.compressToEncodedURIComponent(config)>`
/// (verified against `live-codes/livecodes` `src/livecodes/core.ts` & `config/build-config.ts`):
/// `mode: "result"` hides both the LiveCodes toolbar and editor chrome completely.
pub fn build_livecodes_fixed_url(identity: &FixedUrlIdentity) -> String {
    build_livecodes_fixed_url_with_base(identity, DEFAULT_NTFY_BASE_URL)
}

/// Builds the permanent, secret-free LiveCodes URL with an explicit `ntfy_base_url`
/// and the default EMQX MQTT5 WSS backup URL ([`DEFAULT_MQTT_WSS_URL`]).
pub fn build_livecodes_fixed_url_with_base(
    identity: &FixedUrlIdentity,
    ntfy_base_url: &str,
) -> String {
    build_livecodes_fixed_url_with_endpoints(identity, ntfy_base_url, DEFAULT_MQTT_WSS_URL)
}

/// Builds the permanent, secret-free LiveCodes URL with explicit `ntfy_base_url` and `mqtt_wss_url`.
pub fn build_livecodes_fixed_url_with_endpoints(
    identity: &FixedUrlIdentity,
    ntfy_base_url: &str,
    mqtt_wss_url: &str,
) -> String {
    let config = LiveCodesConfig {
        title: "Dorat Remote",
        mode: "result",
        view: "result",
        theme: "dark",
        tools: LiveCodesTools {
            enabled: [],
            active: "",
            status: "none",
        },
        head: "<meta charset=\"UTF-8\" /><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover\" /><meta name=\"color-scheme\" content=\"dark light\" /><meta name=\"theme-color\" content=\"#0d1117\" />",
        markup: LiveCodesEditor {
            language: "html",
            content: BOOTSTRAP_BODY.to_string(),
        },
        style: LiveCodesEditor {
            language: "css",
            content: BOOTSTRAP_CSS.to_string(),
        },
        script: LiveCodesEditor {
            language: "javascript",
            content: build_bootstrap_js(
                &identity.topic_id,
                &identity.ed25519_public_key_b64,
                ntfy_base_url,
                mqtt_wss_url,
            ),
        },
    };
    let json = serde_json::to_string(&config).expect("serialize LiveCodes config");
    let compressed = compress_to_encoded_uri_component(&json);
    format!("{LIVECODES_BASE_URL}/?mode=result#code/{compressed}")
}
