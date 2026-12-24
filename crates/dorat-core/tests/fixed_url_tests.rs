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
fn test_lz_string_and_bootstrap_js_roundtrip_with_node() {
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

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let older = id
        .sign_announcement("https://old-tunnel.trycloudflare.com", "cloudflare", now - 120)
        .unwrap();
    let newer = id
        .sign_announcement("https://new-tunnel.tunnl.gg", "tunnl.gg", now)
        .unwrap();
    let mut tampered = newer.clone();
    tampered.url = "https://evil.example.com:443".to_string();
    tampered.ts = now + 10;
    let future_skew_valid = id
        .sign_announcement("https://skew-tunnel.tunnl.gg", "tunnl.gg", now + 600)
        .unwrap();

    let payload = serde_json::json!({
        "samples": samples,
        "compressed": compressed_samples,
        "livecodesCode": livecodes_code,
        "topicId": id.topic_id,
        "publicKeyB64": id.ed25519_public_key_b64,
        "seedB64": id.ed25519_seed_b64,
        "older": older,
        "newer": newer,
        "tampered": tampered,
        "futureSkewValid": future_skew_valid,
    });

    // Reference lz-string decompressFromEncodedURIComponent + execute bootstrap script in mock DOM
    // testing BOTH WebCrypto Ed25519 AND pure-JS BigInt Ed25519 fallback.
    let js_script = r##"
const fs = require('node:fs');
const assert = require('node:assert/strict');
const vm = require('node:vm');

const data = JSON.parse(fs.readFileSync(0, 'utf8'));

// Exact lz-string decompressFromEncodedURIComponent implementation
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
    resb = d.val & d.position;
    d.position >>= 1;
    if (d.position === 0) { d.position = resetValue; d.val = getNextValue(d.index++); }
    bits |= (resb > 0 ? 1 : 0) * power;
    power <<= 1;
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

// 1. Verify lz-string round-trip across ASCII, repetition, CJK, and emoji
for (let i = 0; i < data.samples.length; i++) {
  if (data.samples[i] === "") {
    assert.equal(data.compressed[i], "");
    continue;
  }
  const got = decompressFromEncodedURIComponent(data.compressed[i]);
  assert.equal(got, data.samples[i], `lz-string mismatch for sample ${i}`);
}

// 2. Decompress the real LiveCodes config payload and verify schema + no secrets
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

// 3. Execute bootstrap JS in both WebCrypto-Ed25519 mode and pure-JS BigInt fallback mode
const ndjson = [
  JSON.stringify({ event: "open", topic: data.topicId }),
  JSON.stringify({ event: "message", message: "not json spam" }),
  JSON.stringify({ event: "message", message: JSON.stringify({ v: 1, topic: data.topicId, url: "https://unsigned.example.com:443", provider: "spam", ts: 9999999999, exp: 9999999999, sig: "AAAA" }) }),
  JSON.stringify({ event: "message", message: JSON.stringify(data.older) }),
  JSON.stringify({ event: "message", message: JSON.stringify(data.tampered) }),
  JSON.stringify({ event: "message", message: JSON.stringify(data.newer) }),
].join("\n");

async function runBootstrapTest(disableWebCryptoEd25519) {
  const rootStyleVars = {};
  const docStyleVars = {};
  const els = {
    "dorat-boot-root": { style: { setProperty(k, v) { rootStyleVars[k] = v; } } },
    "dorat-boot-status": { textContent: "", hidden: false },
    "dorat-boot-form": { hidden: true, addEventListener() {} },
    "dorat-boot-pw": { value: "", focus() {} },
    "dorat-boot-submit": { disabled: false },
    "dorat-boot-retry": { hidden: true, addEventListener() {} },
    "dorat-boot-error": { textContent: "", hidden: true },
    "dorat-boot-meta": { textContent: "", hidden: true },
  };
  const headChildren = [];
  const doc = {
    head: {
      firstChild: null,
      insertBefore(el) { headChildren.unshift(el); this.firstChild = el; },
      appendChild(el) { headChildren.push(el); },
      querySelector() { return null; },
    },
    documentElement: {
      attrs: {},
      setAttribute(k, v) { this.attrs[k] = v; },
      getAttribute(k) { return this.attrs[k]; },
      style: { setProperty(k, v) { docStyleVars[k] = v; } },
    },
    getElementById(id) { return els[id] || headChildren.find((x) => x.id === id) || null; },
    querySelector() { return null; },
    createElement(tag) {
      return { tag, id: "", attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; } };
    },
  };
  const realCrypto = globalThis.crypto;
  const mockCrypto = {
    subtle: {
      digest: realCrypto.subtle.digest.bind(realCrypto.subtle),
      importKey: disableWebCryptoEd25519
        ? async () => { throw new Error("Ed25519 unsupported"); }
        : realCrypto.subtle.importKey.bind(realCrypto.subtle),
      verify: disableWebCryptoEd25519
        ? async () => { throw new Error("Ed25519 unsupported"); }
        : realCrypto.subtle.verify.bind(realCrypto.subtle),
    },
  };
  let loginStatus = 200;
  let ntfyFail = false;
  let ntfyPolls = 0;
  const calls = [];
  const mockFetch = async (url, opts) => {
    calls.push({ url, opts });
    if (url.includes("/json?poll=1&since=12h")) {
      ntfyPolls++;
      assert.ok(opts && opts.signal, "discoverEndpoint must attach AbortSignal timeout");
      if (ntfyFail) throw new Error("ntfy down");
      return { ok: true, status: 200, text: async () => ndjson };
    }
    if (url.endsWith("/_remote/status")) {
      assert.ok(opts && opts.signal, "fetchStatus must attach AbortSignal timeout");
      return { ok: true, status: 200, json: async () => ({ ok: true, theme: { name: "Test", is_dark: true, background: "#112233", foreground: "#ddeeff", palette: ["#000","#f00","#0f0","#ff0","#00f","#f0f","#0ff","#fff"] } }) };
    }
    if (url.endsWith("/_remote/login")) {
      assert.equal(opts.headers["X-Dorat-Bootstrap"], "1");
      if (loginStatus === 401) {
        return { ok: false, status: 401, json: async () => ({ ok: false }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true, session_token: "tok-test-123" }) };
    }
    throw new Error("unexpected fetch: " + url);
  };
  const sandbox = {
    document: doc,
    window: {},
    crypto: mockCrypto,
    fetch: mockFetch,
    AbortController,
    URL,
    TextEncoder,
    Uint8Array,
    BigInt,
    atob,
    JSON,
    Math,
    Number,
    Array,
    Object,
    Promise,
    Error,
    RegExp,
    Date,
    setTimeout,
    clearTimeout,
    encodeURIComponent,
  };
  vm.runInNewContext(config.script.content, sandbox);
  await new Promise((r) => setTimeout(r, 80));
  const boot = sandbox.window.__DORAT_BOOTSTRAP__;
  assert.ok(boot, "bootstrap global missing");
  // Theme vars scoped strictly to #dorat-boot-root, never documentElement
  assert.equal(rootStyleVars["--bg"], "#112233");
  assert.equal(Object.keys(docStyleVars).length, 0, "applyTheme must not write CSS vars to documentElement");
  assert.equal("password" in boot, false, "password must never be readable on bootstrap global");
  assert.equal(typeof boot.setPassword, "function");

  // 1. Resolve with password succeeds
  const resolved = await boot.resolveEndpoint({ password: "secret-password-123" });
  assert.equal(resolved.apiBase, "https://new-tunnel.tunnl.gg");
  assert.equal(resolved.wsUrl, "wss://new-tunnel.tunnl.gg/ws");
  assert.equal(resolved.sessionToken, "tok-test-123");
  assert.equal(resolved.theme.background, "#112233");
  assert.equal(boot.apiBase, "https://new-tunnel.tunnl.gg");
  assert.equal(boot.sessionToken, "tok-test-123");
  boot.setSessionToken("tok-rotated");
  assert.equal(boot.getSessionToken(), "tok-rotated");

  // 2. isReconnect polls ntfy first even when origin is cached
  const pollsBeforeReconnect = ntfyPolls;
  const reconnected = await boot.resolveEndpoint({ isReconnect: true });
  assert.ok(ntfyPolls > pollsBeforeReconnect, "isReconnect must poll ntfy first");
  assert.equal(reconnected.apiBase, "https://new-tunnel.tunnl.gg");

  // 3. Transient ntfy failure during isReconnect falls back to reachable cached origin
  ntfyFail = true;
  const fallbackRes = await boot.resolveEndpoint({ isReconnect: true });
  assert.equal(fallbackRes.apiBase, "https://new-tunnel.tunnl.gg");
  ntfyFail = false;

  // 4. clearCredentials + resolveEndpoint with no password throws status=401 & authError=true
  boot.clearCredentials();
  let noPwErr = null;
  try { await boot.resolveEndpoint({ isReconnect: true }); } catch (e) { noPwErr = e; }
  assert.ok(noPwErr, "expected auth error when password cleared");
  assert.equal(noPwErr.status, 401);
  assert.equal(noPwErr.authError, true);

  // 5. setPassword + HTTP 401 from /_remote/login throws status=401 & authError=true & code=AUTH_INVALID
  boot.setPassword("wrong-password");
  loginStatus = 401;
  let badPwErr = null;
  try { await boot.resolveEndpoint({ isReconnect: true }); } catch (e) { badPwErr = e; }
  assert.ok(badPwErr, "expected auth error on HTTP 401");
  assert.equal(badPwErr.status, 401);
  assert.equal(badPwErr.authError, true);
  assert.equal(badPwErr.code, "AUTH_INVALID");
  loginStatus = 200;

  // 6. setPassword with new valid password recovers on next resolveEndpoint
  boot.setPassword("rotated-password-456");
  const recovered = await boot.resolveEndpoint({ isReconnect: true });
  assert.equal(recovered.sessionToken, "tok-test-123");
}

async function runAutoPollAndSkewTest() {
  let pollAttempt = 0;
  let scheduledDelays = [];
  const els = {
    "dorat-boot-root": { style: { setProperty() {} } },
    "dorat-boot-status": { textContent: "", hidden: false },
    "dorat-boot-form": { hidden: true, addEventListener() {} },
    "dorat-boot-pw": { value: "", focus() {} },
    "dorat-boot-submit": { disabled: false },
    "dorat-boot-retry": { hidden: true, addEventListener() {} },
    "dorat-boot-error": { textContent: "", hidden: true },
    "dorat-boot-meta": { textContent: "", hidden: true },
  };
  const doc = {
    head: { firstChild: null, insertBefore() {}, appendChild() {}, querySelector() { return null; } },
    documentElement: { attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; }, style: { setProperty() {} } },
    getElementById(id) { return els[id] || null; },
    querySelector() { return null; },
    createElement(tag) { return { tag, attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; } }; },
  };
  const mockFetch = async (url) => {
    if (url.includes("/json?poll=1&since=12h")) {
      pollAttempt++;
      if (pollAttempt === 1) {
        return { ok: true, status: 200, text: async () => "" };
      }
      const skewedLine = JSON.stringify({ event: "message", message: JSON.stringify(data.futureSkewValid) });
      return { ok: true, status: 200, text: async () => skewedLine };
    }
    if (url.endsWith("/_remote/status")) {
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }
    throw new Error("unexpected fetch: " + url);
  };
  const fastTimeout = (fn, ms) => {
    if (ms === 3000) {
      scheduledDelays.push(ms);
      return setTimeout(fn, 20);
    }
    return setTimeout(fn, ms);
  };
  const sandbox = {
    document: doc,
    window: {},
    crypto: globalThis.crypto,
    fetch: mockFetch,
    AbortController,
    URL,
    TextEncoder,
    Uint8Array,
    BigInt,
    atob,
    JSON,
    Math,
    Number,
    Array,
    Object,
    Promise,
    Error,
    RegExp,
    Date,
    setTimeout: fastTimeout,
    clearTimeout,
    encodeURIComponent,
  };
  vm.runInNewContext(config.script.content, sandbox);
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(pollAttempt, 1);
  assert.equal(els["dorat-boot-retry"].hidden, false, "retry button must stay visible while waiting");
  assert.ok(els["dorat-boot-status"].textContent.includes("Waiting for Dorat host"), els["dorat-boot-status"].textContent);
  assert.ok(els["dorat-boot-error"].textContent.includes("messages=0"), els["dorat-boot-error"].textContent);
  assert.deepEqual(scheduledDelays, [3000], "must auto-poll every 3000ms on NO_ENDPOINT");

  await new Promise((r) => setTimeout(r, 80));
  assert.equal(pollAttempt, 2, "must auto-poll and recover without user click");
  assert.equal(els["dorat-boot-form"].hidden, false, "login form must appear after auto-discovery");
  assert.equal(els["dorat-boot-retry"].hidden, true, "retry button must hide after auto-discovery");
  assert.equal(els["dorat-boot-error"].textContent, "");
  assert.equal(sandbox.window.__DORAT_BOOTSTRAP__.apiBase, "https://skew-tunnel.tunnl.gg");
}

async function runStaleEndpointAutoPollTest() {
  let pollAttempt = 0;
  let scheduledDelays = [];
  const els = {
    "dorat-boot-root": { style: { setProperty() {} } },
    "dorat-boot-status": { textContent: "", hidden: false },
    "dorat-boot-form": { hidden: true, addEventListener() {} },
    "dorat-boot-pw": { value: "", focus() {} },
    "dorat-boot-submit": { disabled: false },
    "dorat-boot-retry": { hidden: true, addEventListener() {} },
    "dorat-boot-open": { hidden: true, href: "", removeAttribute(k) { if (k === "href") this.href = ""; } },
    "dorat-boot-error": { textContent: "", hidden: true },
    "dorat-boot-meta": { textContent: "", hidden: true },
  };
  const doc = {
    head: { firstChild: null, insertBefore() {}, appendChild() {}, querySelector() { return null; } },
    documentElement: { attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; }, style: { setProperty() {} } },
    getElementById(id) { return els[id] || null; },
    querySelector() { return null; },
    createElement(tag) { return { tag, attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; } }; },
  };
  const mockFetch = async (url) => {
    if (url.includes("/json?poll=1&since=12h")) {
      pollAttempt++;
      const ann = pollAttempt === 1 ? data.older : data.newer;
      return { ok: true, status: 200, text: async () => JSON.stringify({ event: "message", message: JSON.stringify(ann) }) };
    }
    if (url === "https://old-tunnel.trycloudflare.com/_remote/status") {
      throw new Error("Failed to fetch (stale tunnel / DNS propagating)");
    }
    if (url === "https://new-tunnel.tunnl.gg/_remote/status") {
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }
    throw new Error("unexpected fetch: " + url);
  };
  const fastTimeout = (fn, ms) => {
    if (ms === 3000) {
      scheduledDelays.push(ms);
      return setTimeout(fn, 20);
    }
    return setTimeout(fn, ms);
  };
  const sandbox = {
    document: doc,
    window: {},
    crypto: globalThis.crypto,
    fetch: mockFetch,
    AbortController,
    URL,
    TextEncoder,
    Uint8Array,
    BigInt,
    atob,
    JSON,
    Math,
    Number,
    Array,
    Object,
    Promise,
    Error,
    RegExp,
    Date,
    setTimeout: fastTimeout,
    clearTimeout,
    encodeURIComponent,
  };
  vm.runInNewContext(config.script.content, sandbox);
  await new Promise((r) => setTimeout(r, 12));
  assert.equal(pollAttempt, 1);
  assert.equal(sandbox.window.__DORAT_BOOTSTRAP__.apiBase, null, "must clear stale state.origin on fetchStatus failure");
  assert.equal(els["dorat-boot-retry"].hidden, false, "retry button must stay visible while retrying");
  assert.equal(els["dorat-boot-open"].hidden, false, "direct open button must appear when tunnel fetch fails");
  assert.equal(els["dorat-boot-open"].href, "https://old-tunnel.trycloudflare.com", "direct open button must target discovered tunnel origin");
  assert.ok(els["dorat-boot-status"].textContent.includes("become reachable"), els["dorat-boot-status"].textContent);
  assert.deepEqual(scheduledDelays, [3000], "must auto-retry every 3000ms on transient fetchStatus failure");

  await new Promise((r) => setTimeout(r, 80));
  assert.equal(pollAttempt, 2, "must re-poll ntfy after stale fetchStatus failure");
  assert.equal(els["dorat-boot-form"].hidden, false, "login form must appear after discovering new tunnel");
  assert.equal(els["dorat-boot-retry"].hidden, true, "retry button must hide after recovery");
  assert.equal(els["dorat-boot-open"].hidden, true, "direct open button must hide after recovery");
  assert.equal(els["dorat-boot-error"].textContent, "");
  assert.equal(sandbox.window.__DORAT_BOOTSTRAP__.apiBase, "https://new-tunnel.tunnl.gg");
}

function encodeMqttVarint(n) {
  const out = [];
  do {
    let b = n & 0x7f;
    n >>>= 7;
    if (n > 0) b |= 0x80;
    out.push(b);
  } while (n > 0);
  return Uint8Array.from(out);
}
function encodeMqttPublish(topic, payloadStr) {
  const te = new TextEncoder();
  const tb = te.encode(topic);
  const pb = te.encode(payloadStr);
  const body = new Uint8Array(2 + tb.length + 1 + pb.length);
  body[0] = (tb.length >> 8) & 255;
  body[1] = tb.length & 255;
  body.set(tb, 2);
  body[2 + tb.length] = 0; // MQTT 5.0 properties len = 0
  body.set(pb, 2 + tb.length + 1);
  const vl = encodeMqttVarint(body.length);
  const pkt = new Uint8Array(1 + vl.length + body.length);
  pkt[0] = 0x31; // PUBLISH QoS0 + RETAIN
  pkt.set(vl, 1);
  pkt.set(body, 1 + vl.length);
  return pkt;
}
function concatU8(arrs) {
  const total = arrs.reduce((s, a) => s + a.length, 0);
  const out = new Uint8Array(total);
  let off = 0;
  for (const a of arrs) { out.set(a, off); off += a.length; }
  return out;
}

async function runMqttFallbackTest(disableWebCryptoEd25519) {
  const els = {
    "dorat-boot-root": { style: { setProperty() {} } },
    "dorat-boot-status": { textContent: "", hidden: false },
    "dorat-boot-form": { hidden: true, addEventListener() {} },
    "dorat-boot-pw": { value: "", focus() {} },
    "dorat-boot-submit": { disabled: false },
    "dorat-boot-retry": { hidden: true, addEventListener() {} },
    "dorat-boot-error": { textContent: "", hidden: true },
    "dorat-boot-meta": { textContent: "", hidden: true },
  };
  const doc = {
    head: { firstChild: null, insertBefore() {}, appendChild() {}, querySelector() { return null; } },
    documentElement: { attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; }, style: { setProperty() {} } },
    getElementById(id) { return els[id] || null; },
    querySelector() { return null; },
    createElement(tag) { return { tag, attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; } }; },
  };
  const realCrypto = globalThis.crypto;
  const mockCrypto = {
    getRandomValues: realCrypto.getRandomValues.bind(realCrypto),
    subtle: {
      digest: realCrypto.subtle.digest.bind(realCrypto.subtle),
      importKey: disableWebCryptoEd25519
        ? async () => { throw new Error("Ed25519 unsupported"); }
        : realCrypto.subtle.importKey.bind(realCrypto.subtle),
      verify: disableWebCryptoEd25519
        ? async () => { throw new Error("Ed25519 unsupported"); }
        : realCrypto.subtle.verify.bind(realCrypto.subtle),
    },
  };
  let mqttUrls = [];
  let sawConnect = false;
  let sawSubscribeTopic = null;
  let sawReqProbeTopic = null;
  let sawDisconnect = false;
  class MockWebSocket {
    constructor(url, protocols) {
      this.url = url;
      this.protocols = protocols;
      this.readyState = 0;
      this.binaryType = "blob";
      mqttUrls.push({ url, protocols });
      setTimeout(() => {
        this.readyState = 1;
        if (this.onopen) this.onopen({});
      }, 2);
    }
    send(raw) {
      const b = raw instanceof Uint8Array ? raw : new Uint8Array(raw);
      const pktType = b[0] >> 4;
      if (pktType === 1) {
        // CONNECT: verify protocol "MQTT" + level 5 + CleanStart 0x02
        sawConnect = true;
        // Skip fixed header (1 + varint)
        let off = 1;
        while (b[off++] & 0x80) {}
        assert.equal(b[off], 0);
        assert.equal(b[off + 1], 4);
        assert.equal(new TextDecoder().decode(b.subarray(off + 2, off + 6)), "MQTT");
        assert.equal(b[off + 6], 5, "must use MQTT 5.0");
        assert.equal(b[off + 7], 0x02, "must set Clean Start");
        // Reply CONNACK Success
        setTimeout(() => {
          const connack = new Uint8Array([0x20, 0x03, 0x00, 0x00, 0x00]);
          if (this.onmessage) this.onmessage({ data: connack.buffer });
        }, 2);
      } else if (pktType === 8) {
        // SUBSCRIBE: parse topic filter
        let off = 1;
        while (b[off++] & 0x80) {}
        off += 2; // packet id
        while (b[off++] & 0x80) {} // properties len
        const tlen = (b[off] << 8) | b[off + 1];
        sawSubscribeTopic = new TextDecoder().decode(b.subarray(off + 2, off + 2 + tlen));
        // Reply SUBACK only (simulating empty retained store); wait for /req probe!
        const suback = new Uint8Array([0x90, 0x04, 0x00, 0x01, 0x00, 0x00]);
        setTimeout(() => {
          if (this.onmessage) this.onmessage({ data: suback.buffer });
        }, 2);
      } else if (pktType === 3) {
        // PUBLISH probe to dorat/fixed-url/<topicId>/req -> reply tampered + valid signed PUBLISH!
        let off = 1;
        while (b[off++] & 0x80) {}
        const tlen = (b[off] << 8) | b[off + 1];
        sawReqProbeTopic = new TextDecoder().decode(b.subarray(off + 2, off + 2 + tlen));
        const pubTampered = encodeMqttPublish(sawSubscribeTopic, JSON.stringify(data.tampered));
        const pubValid = encodeMqttPublish(sawSubscribeTopic, JSON.stringify(data.newer));
        const combined = concatU8([pubTampered, pubValid]);
        setTimeout(() => {
          if (this.onmessage) this.onmessage({ data: combined.buffer });
        }, 2);
      } else if (pktType === 14) {
        sawDisconnect = true;
      }
    }
    close() {
      this.readyState = 3;
    }
  }
  const mockFetch = async (url, opts) => {
    if (url.includes("ntfy2.com")) {
      throw new TypeError("Failed to fetch");
    }
    if (url.endsWith("/_remote/status")) {
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }
    if (url.endsWith("/_remote/login")) {
      assert.equal(opts.headers["X-Dorat-Bootstrap"], "1");
      return { ok: true, status: 200, json: async () => ({ ok: true, session_token: "tok-mqtt-ok" }) };
    }
    throw new Error("unexpected fetch: " + url);
  };
  const sandbox = {
    document: doc,
    window: {},
    crypto: mockCrypto,
    fetch: mockFetch,
    WebSocket: MockWebSocket,
    AbortController,
    URL,
    TextEncoder,
    TextDecoder,
    ArrayBuffer,
    Uint8Array,
    BigInt,
    atob,
    JSON,
    Math,
    Number,
    Array,
    Object,
    Promise,
    Error,
    RegExp,
    Date,
    setTimeout,
    clearTimeout,
    encodeURIComponent,
  };
  vm.runInNewContext(config.script.content, sandbox);
  await new Promise((r) => setTimeout(r, 80));
  assert.equal(mqttUrls.length, 1, "must fall back to EMQX MQTT WSS when ntfy2.com fails");
  assert.equal(mqttUrls[0].url, "wss://broker.emqx.io:8084/mqtt");
  assert.deepEqual(Array.from(mqttUrls[0].protocols), ["mqtt"]);
  assert.equal(sawConnect, true);
  assert.equal(sawSubscribeTopic, "dorat/fixed-url/" + data.topicId);
  assert.equal(sawReqProbeTopic, "dorat/fixed-url/" + data.topicId + "/req");
  assert.equal(sawDisconnect, true);
  assert.equal(els["dorat-boot-form"].hidden, false);
  assert.equal(els["dorat-boot-error"].textContent, "");
  assert.equal(sandbox.window.__DORAT_BOOTSTRAP__.apiBase, "https://new-tunnel.tunnl.gg");

  const resolved = await sandbox.window.__DORAT_BOOTSTRAP__.resolveEndpoint({ password: "secret" });
  assert.equal(resolved.apiBase, "https://new-tunnel.tunnl.gg");
  assert.equal(resolved.sessionToken, "tok-mqtt-ok");
}

async function runMqttBothFailTest() {
  let scheduledDelays = [];
  const els = {
    "dorat-boot-root": { style: { setProperty() {} } },
    "dorat-boot-status": { textContent: "", hidden: false },
    "dorat-boot-form": { hidden: true, addEventListener() {} },
    "dorat-boot-pw": { value: "", focus() {} },
    "dorat-boot-submit": { disabled: false },
    "dorat-boot-retry": { hidden: true, addEventListener() {} },
    "dorat-boot-error": { textContent: "", hidden: true },
    "dorat-boot-meta": { textContent: "", hidden: true },
  };
  const doc = {
    head: { firstChild: null, insertBefore() {}, appendChild() {}, querySelector() { return null; } },
    documentElement: { attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; }, style: { setProperty() {} } },
    getElementById(id) { return els[id] || null; },
    querySelector() { return null; },
    createElement(tag) { return { tag, attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; } }; },
  };
  class FailingWebSocket {
    constructor() {
      setTimeout(() => { if (this.onerror) this.onerror({}); }, 2);
    }
    close() {}
  }
  const fastTimeout = (fn, ms) => {
    if (ms === 3000) {
      scheduledDelays.push(ms);
      return setTimeout(() => {}, 5000);
    }
    return setTimeout(fn, ms);
  };
  const sandbox = {
    document: doc,
    window: {},
    crypto: globalThis.crypto,
    fetch: async () => { throw new TypeError("Failed to fetch"); },
    WebSocket: FailingWebSocket,
    AbortController,
    URL,
    TextEncoder,
    TextDecoder,
    ArrayBuffer,
    Uint8Array,
    BigInt,
    atob,
    JSON,
    Math,
    Number,
    Array,
    Object,
    Promise,
    Error,
    RegExp,
    Date,
    setTimeout: fastTimeout,
    clearTimeout,
    encodeURIComponent,
  };
  vm.runInNewContext(config.script.content, sandbox);
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(els["dorat-boot-retry"].hidden, false);
  assert.ok(els["dorat-boot-error"].textContent.includes("ntfy2.com"), els["dorat-boot-error"].textContent);
  assert.ok(els["dorat-boot-error"].textContent.includes("MQTT backup failed"), els["dorat-boot-error"].textContent);
  assert.deepEqual(scheduledDelays, [3000]);
}

(async () => {
  await runBootstrapTest(false);
  await runBootstrapTest(true);
  await runAutoPollAndSkewTest();
  await runStaleEndpointAutoPollTest();
  await runMqttFallbackTest(false);
  await runMqttFallbackTest(true);
  await runMqttBothFailTest();
  console.log("OK");
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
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
