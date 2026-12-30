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

const BOOTSTRAP_CSS: &str = include_str!("../../../web/bootstrap/bootstrap.css");

const BOOTSTRAP_BODY: &str = include_str!("../../../web/bootstrap/bootstrap.html");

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

    const BOOTSTRAP_JS_TEMPLATE: &str = include_str!("../../../web/bootstrap/bootstrap.js");

    BOOTSTRAP_JS_TEMPLATE
        .replace("\r\n", "\n")
        .replace("__DORAT_CFG_JSON__", &cfg_json)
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
