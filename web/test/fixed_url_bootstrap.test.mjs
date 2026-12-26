import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const BOOTSTRAP_DIR = path.resolve(__dirname, "../bootstrap");
const BOOTSTRAP_CSS = fs.readFileSync(path.join(BOOTSTRAP_DIR, "bootstrap.css"), "utf8");
const BOOTSTRAP_HTML = fs.readFileSync(path.join(BOOTSTRAP_DIR, "bootstrap.html"), "utf8");
const BOOTSTRAP_JS_TEMPLATE = fs.readFileSync(path.join(BOOTSTRAP_DIR, "bootstrap.js"), "utf8");

const DOMAIN = "dorat-fixed-url-v1";
const TOPIC_ID = "dorat-0123456789abcdef0123456789abcdef";
const NTFY_BASE = "https://ntfy2.com";
const MQTT_WSS = "wss://broker.emqx.io:8084/mqtt";

function bytesToBase64Url(bytes) {
  return Buffer.from(bytes)
    .toString("base64")
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/g, "");
}

function canonicalPayload(ann) {
  const u = new URL(ann.url);
  const port = u.port || "443";
  const canonical = `${u.protocol}//${u.hostname}:${port}`;
  return [
    DOMAIN,
    ann.topic,
    canonical,
    ann.provider,
    String(ann.ts),
    String(ann.exp),
  ].join("\n");
}

async function createTestIdentity() {
  const keyPair = await webcrypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  const rawPub = new Uint8Array(await webcrypto.subtle.exportKey("raw", keyPair.publicKey));
  const publicKeyB64 = bytesToBase64Url(rawPub);

  async function sign(url, provider, ts, exp = ts + 7200) {
    const u = new URL(url);
    const canonical = `${u.protocol}//${u.hostname}:${u.port || "443"}`;
    const ann = { v: 1, topic: TOPIC_ID, url: canonical, provider, ts, exp };
    const sigBuf = await webcrypto.subtle.sign(
      { name: "Ed25519" },
      keyPair.privateKey,
      new TextEncoder().encode(canonicalPayload(ann)),
    );
    return { ...ann, sig: bytesToBase64Url(new Uint8Array(sigBuf)) };
  }

  return { topicId: TOPIC_ID, publicKeyB64, sign };
}

function buildBootstrapScript(identity) {
  const cfg = JSON.stringify({
    topicId: identity.topicId,
    publicKeyB64: identity.publicKeyB64,
    ntfyBase: NTFY_BASE,
    mqttWss: MQTT_WSS,
  });
  return BOOTSTRAP_JS_TEMPLATE.replace("__DORAT_CFG_JSON__", cfg);
}

function createMockDom() {
  const rootStyleVars = {};
  const docStyleVars = {};
  const els = {
    "dorat-boot-root": { style: { setProperty(k, v) { rootStyleVars[k] = v; } } },
    "dorat-boot-status": { textContent: "", hidden: false },
    "dorat-boot-form": { hidden: true, addEventListener() {} },
    "dorat-boot-pw": { value: "", focus() {} },
    "dorat-boot-submit": { disabled: false },
    "dorat-boot-retry": { hidden: true, addEventListener() {} },
    "dorat-boot-open": {
      hidden: true,
      href: "",
      removeAttribute(k) {
        if (k === "href") this.href = "";
      },
    },
    "dorat-boot-error": { textContent: "", hidden: true },
    "dorat-boot-meta": { textContent: "", hidden: true },
  };
  const headChildren = [];
  const doc = {
    head: {
      firstChild: null,
      insertBefore(el) {
        headChildren.unshift(el);
        this.firstChild = el;
      },
      appendChild(el) {
        headChildren.push(el);
      },
      querySelector() {
        return null;
      },
    },
    documentElement: {
      attrs: {},
      setAttribute(k, v) {
        this.attrs[k] = v;
      },
      getAttribute(k) {
        return this.attrs[k];
      },
      style: {
        setProperty(k, v) {
          docStyleVars[k] = v;
        },
      },
    },
    getElementById(id) {
      return els[id] || headChildren.find((x) => x.id === id) || null;
    },
    querySelector() {
      return null;
    },
    createElement(tag) {
      return {
        tag,
        id: "",
        attrs: {},
        setAttribute(k, v) {
          this.attrs[k] = v;
        },
        getAttribute(k) {
          return this.attrs[k];
        },
      };
    },
  };
  return { doc, els, rootStyleVars, docStyleVars };
}

function createMockCrypto(disableWebCryptoEd25519) {
  return {
    getRandomValues: webcrypto.getRandomValues.bind(webcrypto),
    subtle: {
      digest: webcrypto.subtle.digest.bind(webcrypto.subtle),
      importKey: disableWebCryptoEd25519
        ? async () => {
            throw new Error("Ed25519 unsupported");
          }
        : webcrypto.subtle.importKey.bind(webcrypto.subtle),
      verify: disableWebCryptoEd25519
        ? async () => {
            throw new Error("Ed25519 unsupported");
          }
        : webcrypto.subtle.verify.bind(webcrypto.subtle),
    },
  };
}

function runBootstrap(
  script,
  {
    doc,
    crypto,
    fetchImpl,
    WebSocketImpl,
    setTimeoutImpl = (fn, ms) => setTimeout(fn, ms).unref(),
  },
) {
  const sandbox = {
    document: doc,
    window: {},
    crypto,
    fetch: fetchImpl,
    ...(WebSocketImpl ? { WebSocket: WebSocketImpl } : {}),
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
    setTimeout: setTimeoutImpl,
    clearTimeout,
    encodeURIComponent,
  };
  vm.runInNewContext(script, sandbox);
  return sandbox.window;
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
  for (const a of arrs) {
    out.set(a, off);
    off += a.length;
  }
  return out;
}

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(pred, label, timeoutMs = 3000) {
  const deadline = Date.now() + timeoutMs;
  while (!pred()) {
    assert.ok(Date.now() < deadline, `timed out waiting for: ${label}`);
    await delay(2);
  }
}

test("bootstrap assets scope CSS vars to #dorat-boot-root and contain expected markup", () => {
  assert.ok(BOOTSTRAP_CSS.startsWith("#dorat-boot-root{"));
  assert.ok(!BOOTSTRAP_CSS.includes(":root{"));
  assert.ok(BOOTSTRAP_HTML.includes('id="dorat-boot-root"'));
  assert.ok(BOOTSTRAP_HTML.includes('id="dorat-boot-form"'));
  assert.ok(BOOTSTRAP_JS_TEMPLATE.includes("__DORAT_CFG_JSON__"));
  assert.ok(!BOOTSTRAP_JS_TEMPLATE.includes("__dorat_base__"));
  assert.ok(BOOTSTRAP_JS_TEMPLATE.includes(DOMAIN));
  assert.ok(BOOTSTRAP_JS_TEMPLATE.includes("CFG.mqttWss"));
});

for (const disableWebCryptoEd25519 of [false, true]) {
  const mode = disableWebCryptoEd25519 ? "BigInt Ed25519 fallback" : "WebCrypto Ed25519";

  test(`ntfy discovery succeeds, rejects tampered records, applies scoped theme, and manages auth (${mode})`, async () => {
    const id = await createTestIdentity();
    const now = Math.floor(Date.now() / 1000);
    const older = await id.sign("https://old-tunnel.trycloudflare.com", "cloudflare", now - 120);
    const newer = await id.sign("https://new-tunnel.tunnl.gg", "tunnl.gg", now);
    const tampered = { ...newer, url: "https://evil.example.com:443", ts: now + 10 };
    const ndjson = [
      JSON.stringify({ event: "open", topic: id.topicId }),
      JSON.stringify({ event: "message", message: "not json spam" }),
      JSON.stringify({
        event: "message",
        message: JSON.stringify({
          v: 1,
          topic: id.topicId,
          url: "https://unsigned.example.com:443",
          provider: "spam",
          ts: 9999999999,
          exp: 9999999999,
          sig: "AAAA",
        }),
      }),
      JSON.stringify({ event: "message", message: JSON.stringify(older) }),
      JSON.stringify({ event: "message", message: JSON.stringify(tampered) }),
      JSON.stringify({ event: "message", message: JSON.stringify(newer) }),
    ].join("\n");

    let loginStatus = 200;
    let ntfyFail = false;
    let ntfyPolls = 0;
    const { doc, els, rootStyleVars, docStyleVars } = createMockDom();
    const win = runBootstrap(buildBootstrapScript(id), {
      doc,
      crypto: createMockCrypto(disableWebCryptoEd25519),
      fetchImpl: async (url, opts) => {
        if (url.includes("/json?poll=1&since=12h")) {
          ntfyPolls++;
          assert.ok(opts?.signal, "discoverEndpoint must attach AbortSignal timeout");
          if (ntfyFail) throw new Error("ntfy down");
          return { ok: true, status: 200, text: async () => ndjson };
        }
        if (url.endsWith("/_remote/status")) {
          assert.ok(opts?.signal, "fetchStatus must attach AbortSignal timeout");
          return {
            ok: true,
            status: 200,
            json: async () => ({
              ok: true,
              theme: {
                name: "Test",
                is_dark: true,
                background: "#112233",
                foreground: "#ddeeff",
                palette: ["#000", "#f00", "#0f0", "#ff0", "#00f", "#f0f", "#0ff", "#fff"],
              },
            }),
          };
        }
        if (url.endsWith("/_remote/login")) {
          assert.equal(opts.headers["X-Dorat-Bootstrap"], "1");
          if (loginStatus === 401) {
            return { ok: false, status: 401, json: async () => ({ ok: false }) };
          }
          return { ok: true, status: 200, json: async () => ({ ok: true, session_token: "tok-test-123" }) };
        }
        throw new Error(`unexpected fetch: ${url}`);
      },
    });

    await waitFor(
      () => !els["dorat-boot-form"].hidden && rootStyleVars["--bg"] === "#112233",
      "ntfy discovery form and theme ready",
    );
    const boot = win.__DORAT_BOOTSTRAP__;
    assert.ok(boot, "bootstrap global missing");
    assert.equal(rootStyleVars["--bg"], "#112233");
    assert.equal(Object.keys(docStyleVars).length, 0, "applyTheme must not write CSS vars to documentElement");
    assert.equal("password" in boot, false, "password must never be readable on bootstrap global");

    const resolved = await boot.resolveEndpoint({ password: "secret-password-123" });
    assert.equal(resolved.apiBase, "https://new-tunnel.tunnl.gg");
    assert.equal(resolved.wsUrl, "wss://new-tunnel.tunnl.gg/ws");
    assert.equal(resolved.sessionToken, "tok-test-123");
    assert.equal(resolved.theme.background, "#112233");

    boot.setSessionToken("tok-rotated");
    assert.equal(boot.getSessionToken(), "tok-rotated");

    const pollsBeforeReconnect = ntfyPolls;
    await boot.resolveEndpoint({ isReconnect: true });
    assert.ok(ntfyPolls > pollsBeforeReconnect, "isReconnect must poll ntfy first");

    ntfyFail = true;
    const fallbackRes = await boot.resolveEndpoint({ isReconnect: true });
    assert.equal(fallbackRes.apiBase, "https://new-tunnel.tunnl.gg");
    ntfyFail = false;

    boot.clearCredentials();
    await assert.rejects(() => boot.resolveEndpoint({ isReconnect: true }), (err) => {
      assert.equal(err.status, 401);
      assert.equal(err.authError, true);
      return true;
    });

    boot.setPassword("wrong-password");
    loginStatus = 401;
    await assert.rejects(() => boot.resolveEndpoint({ isReconnect: true }), (err) => {
      assert.equal(err.status, 401);
      assert.equal(err.authError, true);
      assert.equal(err.code, "AUTH_INVALID");
      return true;
    });
    loginStatus = 200;

    boot.setPassword("rotated-password-456");
    const recovered = await boot.resolveEndpoint({ isReconnect: true });
    assert.equal(recovered.sessionToken, "tok-test-123");
  });

  test(`ntfy unreachable falls back to EMQX MQTT 5.0 WSS and rejects tampered announcements (${mode})`, async () => {
    const id = await createTestIdentity();
    const now = Math.floor(Date.now() / 1000);
    const valid = await id.sign("https://new-tunnel.tunnl.gg", "tunnl.gg", now);
    const tampered = { ...valid, url: "https://evil.example.com:443", ts: now + 10 };

    const mqttUrls = [];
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
          sawConnect = true;
          let off = 1;
          while (b[off++] & 0x80) {}
          assert.equal(b[off], 0);
          assert.equal(b[off + 1], 4);
          assert.equal(new TextDecoder().decode(b.subarray(off + 2, off + 6)), "MQTT");
          assert.equal(b[off + 6], 5, "must use MQTT 5.0");
          assert.equal(b[off + 7], 0x02, "must set Clean Start");
          setTimeout(() => {
            if (this.onmessage) this.onmessage({ data: new Uint8Array([0x20, 0x03, 0x00, 0x00, 0x00]).buffer });
          }, 2);
        } else if (pktType === 8) {
          let off = 1;
          while (b[off++] & 0x80) {}
          off += 2;
          while (b[off++] & 0x80) {}
          const tlen = (b[off] << 8) | b[off + 1];
          sawSubscribeTopic = new TextDecoder().decode(b.subarray(off + 2, off + 2 + tlen));
          setTimeout(() => {
            if (this.onmessage) this.onmessage({ data: new Uint8Array([0x90, 0x04, 0x00, 0x01, 0x00, 0x00]).buffer });
          }, 2);
        } else if (pktType === 3) {
          let off = 1;
          while (b[off++] & 0x80) {}
          const tlen = (b[off] << 8) | b[off + 1];
          sawReqProbeTopic = new TextDecoder().decode(b.subarray(off + 2, off + 2 + tlen));
          const combined = concatU8([
            encodeMqttPublish(sawSubscribeTopic, JSON.stringify(tampered)),
            encodeMqttPublish(sawSubscribeTopic, JSON.stringify(valid)),
          ]);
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

    const { doc, els } = createMockDom();
    const win = runBootstrap(buildBootstrapScript(id), {
      doc,
      crypto: createMockCrypto(disableWebCryptoEd25519),
      WebSocketImpl: MockWebSocket,
      fetchImpl: async (url, opts) => {
        if (url.includes("ntfy2.com")) throw new TypeError("Failed to fetch");
        if (url.endsWith("/_remote/status")) return { ok: true, status: 200, json: async () => ({ ok: true }) };
        if (url.endsWith("/_remote/login")) {
          assert.equal(opts.headers["X-Dorat-Bootstrap"], "1");
          return { ok: true, status: 200, json: async () => ({ ok: true, session_token: "tok-mqtt-ok" }) };
        }
        throw new Error(`unexpected fetch: ${url}`);
      },
    });

    await waitFor(
      () => !els["dorat-boot-form"].hidden && sawDisconnect,
      "mqtt fallback form ready",
    );
    assert.equal(mqttUrls.length, 1);
    assert.equal(mqttUrls[0].url, MQTT_WSS);
    assert.deepEqual(Array.from(mqttUrls[0].protocols), ["mqtt"]);
    assert.equal(sawConnect, true);
    assert.equal(sawSubscribeTopic, `dorat/fixed-url/${id.topicId}`);
    assert.equal(sawReqProbeTopic, `dorat/fixed-url/${id.topicId}/req`);
    assert.equal(sawDisconnect, true);
    assert.equal(els["dorat-boot-form"].hidden, false);
    assert.equal(els["dorat-boot-error"].textContent, "");
    assert.equal(win.__DORAT_BOOTSTRAP__.apiBase, "https://new-tunnel.tunnl.gg");

    const resolved = await win.__DORAT_BOOTSTRAP__.resolveEndpoint({ password: "secret" });
    assert.equal(resolved.sessionToken, "tok-mqtt-ok");
  });
}

test("empty ntfy response auto-polls and accepts valid future-skew announcement", async () => {
  const id = await createTestIdentity();
  const now = Math.floor(Date.now() / 1000);
  const futureSkewValid = await id.sign("https://skew-tunnel.tunnl.gg", "tunnl.gg", now + 600);
  let pollAttempt = 0;
  const scheduledDelays = [];
  const retryCbs = [];
  const { doc, els } = createMockDom();

  const win = runBootstrap(buildBootstrapScript(id), {
    doc,
    crypto: webcrypto,
    setTimeoutImpl: (fn, ms) => {
      if (ms === 3000) {
        scheduledDelays.push(ms);
        retryCbs.push(fn);
        return setTimeout(() => {}, 5000).unref();
      }
      return setTimeout(fn, ms).unref();
    },
    fetchImpl: async (url) => {
      if (url.includes("/json?poll=1&since=12h")) {
        pollAttempt++;
        if (pollAttempt === 1) return { ok: true, status: 200, text: async () => "" };
        return {
          ok: true,
          status: 200,
          text: async () => JSON.stringify({ event: "message", message: JSON.stringify(futureSkewValid) }),
        };
      }
      if (url.endsWith("/_remote/status")) return { ok: true, status: 200, json: async () => ({ ok: true }) };
      throw new Error(`unexpected fetch: ${url}`);
    },
  });

  await waitFor(() => retryCbs.length === 1, "first empty-ntfy retry scheduled");
  assert.equal(pollAttempt, 1);
  assert.equal(els["dorat-boot-retry"].hidden, false);
  assert.ok(els["dorat-boot-status"].textContent.includes("Waiting for Dorat host"));
  assert.ok(els["dorat-boot-error"].textContent.includes("messages=0"));
  assert.deepEqual(scheduledDelays, [3000]);

  retryCbs.shift()();
  await waitFor(() => !els["dorat-boot-form"].hidden, "future-skew announcement accepted");
  assert.equal(pollAttempt, 2);
  assert.equal(els["dorat-boot-form"].hidden, false);
  assert.equal(els["dorat-boot-retry"].hidden, true);
  assert.equal(els["dorat-boot-error"].textContent, "");
  assert.equal(win.__DORAT_BOOTSTRAP__.apiBase, "https://skew-tunnel.tunnl.gg");
});

test("stale endpoint failure exposes direct-open link, clears origin, and auto-recovers", async () => {
  const id = await createTestIdentity();
  const now = Math.floor(Date.now() / 1000);
  const older = await id.sign("https://old-tunnel.trycloudflare.com", "cloudflare", now - 120);
  const newer = await id.sign("https://new-tunnel.tunnl.gg", "tunnl.gg", now);
  let pollAttempt = 0;
  const scheduledDelays = [];
  const retryCbs = [];
  const { doc, els } = createMockDom();

  const win = runBootstrap(buildBootstrapScript(id), {
    doc,
    crypto: webcrypto,
    setTimeoutImpl: (fn, ms) => {
      if (ms === 3000) {
        scheduledDelays.push(ms);
        retryCbs.push(fn);
        return setTimeout(() => {}, 5000).unref();
      }
      return setTimeout(fn, ms).unref();
    },
    fetchImpl: async (url) => {
      if (url.includes("/json?poll=1&since=12h")) {
        pollAttempt++;
        const ann = pollAttempt === 1 ? older : newer;
        return {
          ok: true,
          status: 200,
          text: async () => JSON.stringify({ event: "message", message: JSON.stringify(ann) }),
        };
      }
      if (url === "https://old-tunnel.trycloudflare.com/_remote/status") {
        throw new Error("Failed to fetch (stale tunnel / DNS propagating)");
      }
      if (url === "https://new-tunnel.tunnl.gg/_remote/status") {
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      throw new Error(`unexpected fetch: ${url}`);
    },
  });

  await waitFor(() => retryCbs.length === 1, "stale-endpoint retry scheduled");
  assert.equal(pollAttempt, 1);
  assert.equal(win.__DORAT_BOOTSTRAP__.apiBase, null);
  assert.equal(els["dorat-boot-retry"].hidden, false);
  assert.equal(els["dorat-boot-open"].hidden, false);
  assert.equal(els["dorat-boot-open"].href, "https://old-tunnel.trycloudflare.com");
  assert.ok(els["dorat-boot-status"].textContent.includes("become reachable"));
  assert.deepEqual(scheduledDelays, [3000]);

  retryCbs.shift()();
  await waitFor(() => !els["dorat-boot-form"].hidden, "stale endpoint recovered");
  assert.equal(pollAttempt, 2);
  assert.equal(els["dorat-boot-form"].hidden, false);
  assert.equal(els["dorat-boot-retry"].hidden, true);
  assert.equal(els["dorat-boot-open"].hidden, true);
  assert.equal(els["dorat-boot-error"].textContent, "");
  assert.equal(win.__DORAT_BOOTSTRAP__.apiBase, "https://new-tunnel.tunnl.gg");
});

test("both ntfy and MQTT failing surfaces combined error and schedules retry", async () => {
  const id = await createTestIdentity();
  const scheduledDelays = [];
  const { doc, els } = createMockDom();

  class FailingWebSocket {
    constructor() {
      setTimeout(() => {
        if (this.onerror) this.onerror({});
      }, 2);
    }
    close() {}
  }

  runBootstrap(buildBootstrapScript(id), {
    doc,
    crypto: webcrypto,
    WebSocketImpl: FailingWebSocket,
    setTimeoutImpl: (fn, ms) => {
      if (ms === 3000) {
        scheduledDelays.push(ms);
        return setTimeout(() => {}, 5000).unref();
      }
      return setTimeout(fn, ms).unref();
    },
    fetchImpl: async () => {
      throw new TypeError("Failed to fetch");
    },
  });

  await waitFor(() => scheduledDelays.length === 1, "combined-failure retry scheduled");
  assert.equal(els["dorat-boot-retry"].hidden, false);
  assert.ok(els["dorat-boot-error"].textContent.includes("ntfy2.com"));
  assert.ok(els["dorat-boot-error"].textContent.includes("MQTT backup failed"));
  assert.deepEqual(scheduledDelays, [3000]);
});
