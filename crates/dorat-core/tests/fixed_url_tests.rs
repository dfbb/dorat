use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use dorat_core::fixed_url::{
    ANNOUNCEMENT_EXP_SKEW_SECS, ANNOUNCEMENT_TS_FUTURE_SKEW_SECS, DEFAULT_MQTT_BROKER_TLS_ADDR,
    DEFAULT_MQTT_WSS_URL, DEFAULT_NTFY_BASE_URL, FixedUrlError, FixedUrlIdentity,
    LIVECODES_BASE_URL, MQTT_TOPIC_PREFIX, NTFY_REFRESH_INTERVAL_SECS, SIGNED_RECORD_TTL_SECS,
    SignedTunnelAnnouncement, build_fixed_bootstrap_html, build_livecodes_fixed_url,
    compress_to_encoded_uri_component, is_valid_topic_id, normalize_ntfy_base_url,
    normalize_tunnel_https_url, origin_from_canonical_url, verify_announcement,
};
use dorat_core::remote_store::{load_fixed_url_identity, load_or_create_fixed_url_identity};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dorat-fixed-url-{}-{}-{}",
            label,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn test_constants_and_identity_generation_redaction() {
    assert_eq!(DEFAULT_NTFY_BASE_URL, "https://ntfy2.com");
    assert_eq!(DEFAULT_MQTT_BROKER_TLS_ADDR, "broker.emqx.io:8883");
    assert_eq!(DEFAULT_MQTT_WSS_URL, "wss://broker.emqx.io:8084/mqtt");
    assert_eq!(MQTT_TOPIC_PREFIX, "dorat/fixed-url/");
    assert_eq!(NTFY_REFRESH_INTERVAL_SECS, 3600);
    assert_eq!(SIGNED_RECORD_TTL_SECS, 7200);

    let id1 = FixedUrlIdentity::generate().expect("generate id1");
    let id2 = FixedUrlIdentity::generate().expect("generate id2");
    assert_ne!(id1.topic_id, id2.topic_id);
    assert_ne!(id1.ed25519_seed_b64, id2.ed25519_seed_b64);
    assert_ne!(id1.ed25519_public_key_b64, id2.ed25519_public_key_b64);

    assert!(is_valid_topic_id(&id1.topic_id));
    assert!(id1.topic_id.starts_with("dorat-"));
    assert_eq!(id1.topic_id.len(), "dorat-".len() + 32);
    assert_eq!(id1.mqtt_topic(), format!("dorat/fixed-url/{}", id1.topic_id));
    id1.validate().expect("generated identity must validate");

    assert!(!is_valid_topic_id("dorat-ABCD"));
    assert!(!is_valid_topic_id("dorat-0123456789abcdef0123456789abcdeF"));
    assert!(!is_valid_topic_id("other-0123456789abcdef0123456789abcdef"));

    let dbg = format!("{id1:?}");
    assert!(dbg.contains("<redacted>"));
    assert!(
        !dbg.contains(&id1.ed25519_seed_b64),
        "Debug must redact ed25519_seed_b64"
    );
    assert!(dbg.contains(&id1.topic_id));
}

#[test]
fn test_fixed_url_identity_persistence_private_and_never_overwrites() {
    let tmp = TempDir::new("persist");
    let state_dir = tmp.path().join("state");

    assert_eq!(load_fixed_url_identity(&state_dir).unwrap(), None);

    let created = load_or_create_fixed_url_identity(&state_dir).expect("create identity");
    let file_path = state_dir.join("fixed_url_identity.json");
    assert!(file_path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "fixed_url_identity.json must be 0600");
    }

    // Subsequent loads return the exact same identity without overwriting.
    let reloaded = load_or_create_fixed_url_identity(&state_dir).expect("reload identity");
    assert_eq!(reloaded, created);
    assert_eq!(
        load_fixed_url_identity(&state_dir).unwrap(),
        Some(created.clone())
    );

    // Concurrent first-start calls converge on a single winner.
    let race_dir = tmp.path().join("race");
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let dir = race_dir.clone();
            std::thread::spawn(move || load_or_create_fixed_url_identity(&dir).unwrap())
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for r in &results[1..] {
        assert_eq!(r, &results[0], "concurrent creation must agree on one identity");
    }

    // Mismatched public key is rejected rather than silently overwritten.
    let bad_dir = tmp.path().join("bad-pk");
    fs::create_dir_all(&bad_dir).unwrap();
    let mut mismatched = created.clone();
    mismatched.ed25519_public_key_b64 = FixedUrlIdentity::generate()
        .unwrap()
        .ed25519_public_key_b64;
    fs::write(
        bad_dir.join("fixed_url_identity.json"),
        serde_json::to_vec(&mismatched).unwrap(),
    )
    .unwrap();
    assert!(load_fixed_url_identity(&bad_dir).is_err());
    assert!(load_or_create_fixed_url_identity(&bad_dir).is_err());
}

#[test]
fn test_url_and_ntfy_base_normalization() {
    assert_eq!(
        normalize_tunnel_https_url("https://Example-1.TryCloudflare.com/").unwrap(),
        "https://example-1.trycloudflare.com:443"
    );
    assert_eq!(
        normalize_tunnel_https_url("https://demo.tunnl.gg:443").unwrap(),
        "https://demo.tunnl.gg:443"
    );
    assert_eq!(
        origin_from_canonical_url("https://demo.tunnl.gg:443"),
        "https://demo.tunnl.gg"
    );

    for bad in [
        "",
        "http://demo.trycloudflare.com",
        "https://user:pass@demo.trycloudflare.com",
        "https://demo.trycloudflare.com/path",
        "https://demo.trycloudflare.com?a=1",
        "https://demo.trycloudflare.com#frag",
        "https://demo.trycloudflare.com:8443",
        "https://-bad.example.com",
        "https://bad-.example.com",
        "https://bad..example.com",
        "https://[::1]:443",
        "https://space.example.com ",
        "https://evil.example.com\n",
    ] {
        assert!(
            normalize_tunnel_https_url(bad).is_err(),
            "expected rejection for '{bad}'"
        );
    }

    assert_eq!(
        normalize_ntfy_base_url("https://ntfy2.com/").unwrap(),
        "https://ntfy2.com"
    );
    assert_eq!(
        normalize_ntfy_base_url("http://127.0.0.1:8080/").unwrap(),
        "http://127.0.0.1:8080"
    );
    assert!(normalize_ntfy_base_url("http://ntfy2.com").is_err());
}

#[test]
fn test_sign_verify_and_tamper_replay_expiry_rejection() {
    let id = FixedUrlIdentity::generate().unwrap();
    let other = FixedUrlIdentity::generate().unwrap();
    let now = 1_760_000_000u64;

    let ann = id
        .sign_announcement("https://My-Tunnel.TryCloudflare.com/", "cloudflare", now)
        .expect("sign");
    assert_eq!(ann.v, 1);
    assert_eq!(ann.topic, id.topic_id);
    assert_eq!(ann.url, "https://my-tunnel.trycloudflare.com:443");
    assert_eq!(ann.provider, "cloudflare");
    assert_eq!(ann.ts, now);
    assert_eq!(ann.exp, now + SIGNED_RECORD_TTL_SECS);

    let verified = verify_announcement(&ann, &id.topic_id, &id.ed25519_public_key_b64, now)
        .expect("valid signature verifies");
    assert_eq!(verified, "https://my-tunnel.trycloudflare.com:443");

    // Accepted within expiry skew (exp + 60s == now)
    assert!(
        verify_announcement(
            &ann,
            &id.topic_id,
            &id.ed25519_public_key_b64,
            ann.exp + ANNOUNCEMENT_EXP_SKEW_SECS
        )
        .is_ok()
    );

    // Rejected past expiry skew
    assert!(matches!(
        verify_announcement(
            &ann,
            &id.topic_id,
            &id.ed25519_public_key_b64,
            ann.exp + ANNOUNCEMENT_EXP_SKEW_SECS + 1
        ),
        Err(FixedUrlError::Expired { .. })
    ));

    // Rejected with far-future ts
    assert!(matches!(
        verify_announcement(
            &ann,
            &id.topic_id,
            &id.ed25519_public_key_b64,
            now - ANNOUNCEMENT_TS_FUTURE_SKEW_SECS - 1
        ),
        Err(FixedUrlError::InvalidTimestamp { .. })
    ));

    // Tamper each field
    let mut t_url = ann.clone();
    t_url.url = "https://attacker.example.com:443".to_string();
    assert!(matches!(
        verify_announcement(&t_url, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::SignatureVerificationFailed)
    ));

    let mut t_provider = ann.clone();
    t_provider.provider = "tunnl.gg".to_string();
    assert!(matches!(
        verify_announcement(&t_provider, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::SignatureVerificationFailed)
    ));

    let mut t_ts = ann.clone();
    t_ts.ts += 1;
    assert!(matches!(
        verify_announcement(&t_ts, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::SignatureVerificationFailed)
    ));

    let mut t_exp = ann.clone();
    t_exp.exp += 60;
    assert!(matches!(
        verify_announcement(&t_exp, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::SignatureVerificationFailed)
    ));

    let mut t_ver = ann.clone();
    t_ver.v = 2;
    assert!(matches!(
        verify_announcement(&t_ver, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::UnsupportedVersion(2))
    ));

    let mut t_topic = ann.clone();
    t_topic.topic = other.topic_id.clone();
    assert!(matches!(
        verify_announcement(&t_topic, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::TopicMismatch { .. })
    ));

    // Wrong public key rejected
    assert!(matches!(
        verify_announcement(&ann, &id.topic_id, &other.ed25519_public_key_b64, now),
        Err(FixedUrlError::SignatureVerificationFailed)
    ));

    // Non-canonical URL rejected even if checked before sig
    let mut non_canon = ann.clone();
    non_canon.url = "https://my-tunnel.trycloudflare.com".to_string();
    assert!(matches!(
        verify_announcement(&non_canon, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::InvalidTunnelUrl { .. })
    ));

    // exp < ts rejected
    let mut bad_range = ann.clone();
    bad_range.exp = bad_range.ts - 1;
    assert!(matches!(
        verify_announcement(&bad_range, &id.topic_id, &id.ed25519_public_key_b64, now),
        Err(FixedUrlError::InvalidTimestamp { .. })
    ));

    // JSON round-trip preserves validity
    let json = serde_json::to_string(&ann).unwrap();
    let decoded: SignedTunnelAnnouncement = serde_json::from_str(&json).unwrap();
    assert_eq!(
        verify_announcement(&decoded, &id.topic_id, &id.ed25519_public_key_b64, now).unwrap(),
        "https://my-tunnel.trycloudflare.com:443"
    );
}

#[test]
fn test_livecodes_url_determinism_and_no_secrets_embedded() {
    let id = FixedUrlIdentity::generate().unwrap();
    let url1 = build_livecodes_fixed_url(&id);
    let url2 = build_livecodes_fixed_url(&id);
    assert_eq!(url1, url2, "LiveCodes URL must be strictly deterministic");
    assert!(
        url1.starts_with(&format!("{LIVECODES_BASE_URL}/?mode=result#code/")),
        "unexpected LiveCodes URL prefix: {}",
        &url1[..url1.len().min(80)]
    );
    assert!(
        !url1.contains(&id.ed25519_seed_b64),
        "LiveCodes URL must NEVER embed Ed25519 seed"
    );

    let html = build_fixed_bootstrap_html(
        &id.topic_id,
        &id.ed25519_public_key_b64,
        DEFAULT_NTFY_BASE_URL,
    );
    assert!(html.contains(&id.topic_id));
    assert!(html.contains(&id.ed25519_public_key_b64));
    assert!(html.contains(DEFAULT_NTFY_BASE_URL));
    assert!(!html.contains(&id.ed25519_seed_b64));
    assert!(html.contains("window.__DORAT_BOOTSTRAP__"));
    assert!(html.contains("X-Dorat-Bootstrap"));
    assert!(html.contains("dorat-fixed-url-v1"));
    assert!(html.contains("since=12h"));
    assert!(!html.contains("__dorat_base__"), "must not inject cross-origin <base>");
    assert!(html.contains("#dorat-boot-root{"), "bootstrap CSS must scope vars to #dorat-boot-root");
    assert!(!html.contains(":root{"), "bootstrap CSS must not pollute :root");
}

#[test]
fn test_build_fixed_bootstrap_html_byte_identical_to_v0_1_12() {
    use sha2::{Digest, Sha256};

    let html = build_fixed_bootstrap_html(
        "dorat_fixed_test_topic_0123456789abcdef",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        DEFAULT_NTFY_BASE_URL,
    );
    assert_eq!(html.len(), 34223, "HTML byte length drifted from v0.1.12");
    let digest = Sha256::digest(html.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "f50091e8e8e8e527b84729b3cdaa0d9958956db6edd071e7c9cf2eefd1ee551d",
        "build_fixed_bootstrap_html output drifted from v0.1.12"
    );
}

#[test]
fn test_lz_string_and_livecodes_payload_roundtrip_with_node() {
    let node_ok = Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !node_ok {
        eprintln!("skipping Node.js cross-check: node not installed");
        return;
    }

    let id = FixedUrlIdentity::generate().unwrap();
    let samples = [
        "",
        "hello",
        "hello world! hello world! hello world!",
        r#"{"title":"Dorat Remote","mode":"result","emoji":"🚀","cjk":"中文日本語한국어"}"#,
    ];
    let compressed_samples: Vec<String> = samples
        .iter()
        .map(|s| compress_to_encoded_uri_component(s))
        .collect();

    let livecodes_url = build_livecodes_fixed_url(&id);
    let prefix = format!("{LIVECODES_BASE_URL}/?mode=result#code/");
    let livecodes_code = livecodes_url
        .strip_prefix(&prefix)
        .expect("strip livecodes prefix");

    let payload = serde_json::json!({
        "samples": samples,
        "compressed": compressed_samples,
        "livecodesCode": livecodes_code,
        "seedB64": id.ed25519_seed_b64,
    });

    // Reference lz-string decompressFromEncodedURIComponent cross-check + LiveCodes schema check.
    // Behavioral bootstrap JS tests live in web/test/fixed_url_bootstrap.test.mjs.
    let js_script = r##"
const fs = require('node:fs');
const assert = require('node:assert/strict');
const data = JSON.parse(fs.readFileSync(0, 'utf8'));

const keyStrUriSafe = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-$";
const baseReverseDic = {};
function getBaseValue(alphabet, character) {
  if (!baseReverseDic[alphabet]) {
    baseReverseDic[alphabet] = {};
    for (let i = 0; i < alphabet.length; i++) {
      baseReverseDic[alphabet][alphabet.charAt(i)] = i;
    }
  }
  return baseReverseDic[alphabet][character];
}
function decompressFromEncodedURIComponent(input) {
  if (input == null) return "";
  if (input === "") return null;
  input = input.replace(/ /g, "+");
  return _decompress(input.length, 32, (index) => getBaseValue(keyStrUriSafe, input.charAt(index)));
}
function _decompress(length, resetValue, getNextValue) {
  const dictionary = [];
  let enlargeIn = 4, dictSize = 4, numBits = 3, entry = "", result = [], i, w, bits, resb, maxpower, power, c;
  const d = { val: getNextValue(0), position: resetValue, index: 1 };
  for (i = 0; i < 3; i++) dictionary[i] = i;
  bits = 0; maxpower = Math.pow(2, 2); power = 1;
  while (power !== maxpower) {
    resb = d.val & d.position; d.position >>= 1;
    if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
    bits |= (resb > 0 ? 1 : 0) * power; power <<= 1;
  }
  switch (bits) {
    case 0:
      bits = 0; maxpower = Math.pow(2, 8); power = 1;
      while (power !== maxpower) {
        resb = d.val & d.position; d.position >>= 1;
        if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
        bits |= (resb > 0 ? 1 : 0) * power; power <<= 1;
      }
      c = String.fromCharCode(bits); break;
    case 1:
      bits = 0; maxpower = Math.pow(2, 16); power = 1;
      while (power !== maxpower) {
        resb = d.val & d.position; d.position >>= 1;
        if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
        bits |= (resb > 0 ? 1 : 0) * power; power <<= 1;
      }
      c = String.fromCharCode(bits); break;
    case 2:
      return "";
  }
  dictionary[3] = c; w = c; result.push(c);
  while (true) {
    if (d.index > length) return "";
    bits = 0; maxpower = Math.pow(2, numBits); power = 1;
    while (power !== maxpower) {
      resb = d.val & d.position; d.position >>= 1;
      if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
      bits |= (resb > 0 ? 1 : 0) * power; power <<= 1;
    }
    switch (c = bits) {
      case 0:
        bits = 0; maxpower = Math.pow(2, 8); power = 1;
        while (power !== maxpower) {
          resb = d.val & d.position; d.position >>= 1;
          if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
          bits |= (resb > 0 ? 1 : 0) * power; power <<= 1;
        }
        dictionary[dictSize++] = String.fromCharCode(bits); c = dictSize - 1; enlargeIn--; break;
      case 1:
        bits = 0; maxpower = Math.pow(2, 16); power = 1;
        while (power !== maxpower) {
          resb = d.val & d.position; d.position >>= 1;
          if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
          bits |= (resb > 0 ? 1 : 0) * power; power <<= 1;
        }
        dictionary[dictSize++] = String.fromCharCode(bits); c = dictSize - 1; enlargeIn--; break;
      case 2:
        return result.join("");
    }
    if (enlargeIn === 0) { enlargeIn = Math.pow(2, numBits); numBits++; }
    if (dictionary[c]) entry = dictionary[c];
    else if (c === dictSize) entry = w + w.charAt(0);
    else return null;
    result.push(entry);
    dictionary[dictSize++] = w + entry.charAt(0);
    enlargeIn--;
    w = entry;
    if (enlargeIn === 0) { enlargeIn = Math.pow(2, numBits); numBits++; }
  }
}

for (let i = 0; i < data.samples.length; i++) {
  if (data.samples[i] === "") {
    assert.equal(data.compressed[i], "");
    continue;
  }
  assert.equal(decompressFromEncodedURIComponent(data.compressed[i]), data.samples[i], `lz-string mismatch for sample ${i}`);
}

const configJson = decompressFromEncodedURIComponent(data.livecodesCode);
const config = JSON.parse(configJson);
assert.equal(config.title, "Dorat Remote");
assert.equal(config.mode, "result");
assert.equal(config.view, "result");
assert.equal(config.tools.status, "none");
assert.equal(config.markup.language, "html");
assert.equal(config.style.language, "css");
assert.equal(config.script.language, "javascript");
assert.ok(!config.script.content.includes("__dorat_base__"), "must not inject cross-origin <base>");
assert.ok(config.script.content.includes("wss://broker.emqx.io:8084/mqtt"), "must embed EMQX MQTT5 WSS backup URL");
assert.ok(config.style.content.startsWith("#dorat-boot-root{"), "bootstrap CSS must scope vars to #dorat-boot-root");
assert.ok(!configJson.includes(data.seedB64), "seed must never appear in LiveCodes payload");
console.log("OK");
"##;

    let mut child = Command::new("node")
        .arg("-e")
        .arg(js_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn node");
    use std::io::Write as _;
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(serde_json::to_string(&payload).unwrap().as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait node");
    assert!(
        out.status.success(),
        "node verification failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
