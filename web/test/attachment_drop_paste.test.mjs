import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
    TAG_ATTACHMENT_UPLOAD,
    MAX_FRAME_LEN,
    MAX_ATTACHMENT_BYTES,
    encodeWireFrame,
    decodeWireFrame,
    encodeAttachmentUploadFrame,
    createWsClient,
} from "../js/ws.js";

test("TAG_ATTACHMENT_UPLOAD (0x07) encode/decode matches Rust binary layout byte-for-byte", () => {
    assert.equal(TAG_ATTACHMENT_UPLOAD, 0x07);
    assert.equal(MAX_ATTACHMENT_BYTES, 10 * 1024 * 1024);

    const payload = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x01, 0x02]);
    const encoded = encodeWireFrame({
        kind: "attachment_upload",
        request_id: 42,
        tab_id: "tab-9",
        filename_hint: "截图.png",
        data: payload,
    });

    // Verify exact byte layout: [0x07][request_id: u64 LE][tab_id: u16 LE + utf8][hint: u16 LE + utf8][raw]
    const view = new DataView(encoded.buffer, encoded.byteOffset, encoded.byteLength);
    let off = 0;
    assert.equal(encoded[off++], 0x07);
    assert.equal(view.getBigUint64(off, true), 42n);
    off += 8;

    const tabLen = view.getUint16(off, true);
    off += 2;
    assert.equal(tabLen, 5);
    assert.equal(new TextDecoder().decode(encoded.subarray(off, off + tabLen)), "tab-9");
    off += tabLen;

    const hintBytesExpected = new TextEncoder().encode("截图.png");
    const hintLen = view.getUint16(off, true);
    off += 2;
    assert.equal(hintLen, hintBytesExpected.byteLength);
    assert.deepEqual(encoded.subarray(off, off + hintLen), hintBytesExpected);
    off += hintLen;

    assert.deepEqual(encoded.subarray(off), payload);

    // Roundtrip decode via decodeWireFrame & encodeAttachmentUploadFrame
    const decoded = decodeWireFrame(encoded);
    assert.equal(decoded.tag, TAG_ATTACHMENT_UPLOAD);
    assert.equal(decoded.kind, "attachment_upload");
    assert.equal(decoded.request_id, 42);
    assert.equal(decoded.tab_id, "tab-9");
    assert.equal(decoded.filename_hint, "截图.png");
    assert.deepEqual(decoded.data, payload);

    const viaHelper = encodeAttachmentUploadFrame(42, "tab-9", "截图.png", payload);
    assert.deepEqual(viaHelper, encoded);

    // Reject truncated frames and oversized > MAX_FRAME_LEN frames
    assert.throws(() => decodeWireFrame(new Uint8Array([0x07, 1, 2, 3])), /truncated/i);
    assert.throws(
        () =>
            encodeWireFrame({
                kind: "attachment_upload",
                request_id: 1,
                tab_id: "t1",
                filename_hint: "big.png",
                data: new Uint8Array(MAX_FRAME_LEN),
            }),
        RangeError,
    );
});

test("createWsClient sendAttachmentUpload sends uncompressed 0x07 frame and P1-7 guards heartbeat during large uploads", async () => {
    const sockets = [];
    class FakeWebSocket {
        static OPEN = 1;
        constructor(url) {
            this.url = url;
            this.readyState = 0;
            this.bufferedAmount = 0;
            this.sent = [];
            this.closedWith = null;
            this.listeners = new Map();
            sockets.push(this);
        }
        addEventListener(type, fn) {
            if (!this.listeners.has(type)) this.listeners.set(type, []);
            this.listeners.get(type).push(fn);
        }
        emit(type, ev = {}) {
            for (const fn of this.listeners.get(type) ?? []) fn(ev);
        }
        open() {
            this.readyState = 1;
            this.emit("open");
        }
        send(data) {
            this.sent.push(new Uint8Array(data));
        }
        receive(bytes) {
            this.emit("message", { data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) });
        }
        close(code, reason) {
            this.readyState = 3;
            this.closedWith = { code, reason };
            this.emit("close", { code, reason });
        }
    }

    const client = createWsClient({
        url: "ws://127.0.0.1:31577/ws",
        WebSocketImpl: FakeWebSocket,
        pingIntervalMs: 40,
        pongTimeoutMs: 25,
    });
    try {
        client.connect();
        const sock = sockets[0];
        sock.open();

        // 1. sendAttachmentUpload sends raw uncompressed 0x07 binary frame
        const pngBytes = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
        assert.equal(client.sendAttachmentUpload(7, "tab-a", "shot.png", pngBytes), true);
        const uploadFrame = decodeWireFrame(sock.sent[sock.sent.length - 1]);
        assert.equal(uploadFrame.kind, "attachment_upload");
        assert.equal(uploadFrame.request_id, 7);
        assert.equal(uploadFrame.tab_id, "tab-a");
        assert.equal(uploadFrame.filename_hint, "shot.png");
        assert.deepEqual(uploadFrame.data, pngBytes);

        // 2. P1-7 Guard #1: While bufferedAmount > 256 KiB (slow tunnel upload), pongTimer is NOT armed
        sock.bufferedAmount = 512 * 1024;
        await new Promise((r) => setTimeout(r, 110));
        assert.equal(
            sock.closedWith,
            null,
            "must NOT close on pong timeout while upload buffer > 256 KiB",
        );

        // 3. P1-7 Guard #2: Receiving ANY inbound server frame (not just pong) resets/clears pongTimer
        sock.bufferedAmount = 0;
        const ptyFrame = encodeWireFrame({
            kind: "pty_output",
            tab_id: "tab-a",
            seq: 1,
            data: new Uint8Array([0x41]),
        });
        // Send periodic non-pong inbound frames faster than pongTimeoutMs
        for (let i = 0; i < 6; i++) {
            await new Promise((r) => setTimeout(r, 15));
            sock.receive(ptyFrame);
        }
        assert.equal(sock.closedWith, null, "inbound server frames must clear pongTimer");

        // 4. Without buffered data and without inbound frames, normal pong timeout still triggers (4000)
        await new Promise((r) => setTimeout(r, 100));
        assert.deepEqual(sock.closedWith, { code: 4000, reason: "pong timeout" });
    } finally {
        client.disconnect();
    }
});

test("web/js/app.js and web/style.css wire capture-phase paste and #terminal-stage drop hint", () => {
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const appSrc = fs.readFileSync(path.join(dir, "..", "js", "app.js"), "utf8");
    const cssSrc = fs.readFileSync(path.join(dir, "..", "style.css"), "utf8");

    assert.match(appSrc, /attachment\.drop_hint/);
    assert.match(appSrc, /addEventListener\(\s*"paste"/);
    assert.match(cssSrc, /\.terminal-stage\.is-drop-active/);
});
