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
    encodeControlFrame,
    createWsClient,
} from "../js/ws.js";
import {
    MAX_ATTACHMENT_BATCH_BYTES,
    detectImageFormat,
    extractClipboardImageFiles,
    createAttachmentBatchTracker,
} from "../js/app.js";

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

test("detectImageFormat validates PNG/JPEG/WebP/GIF magic bytes and rejects SVG/text/truncated payloads", () => {
    const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00]);
    const jpg = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0x00]);
    const gif87 = new TextEncoder().encode("GIF87a\x01\x00");
    const gif89 = new TextEncoder().encode("GIF89a\x01\x00");
    const webp = new Uint8Array([
        0x52, 0x49, 0x46, 0x46, 0x10, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56,
    ]);

    assert.deepEqual(detectImageFormat(png), { ext: "png", mime: "image/png" });
    assert.deepEqual(detectImageFormat(jpg), { ext: "jpg", mime: "image/jpeg" });
    assert.deepEqual(detectImageFormat(gif87), { ext: "gif", mime: "image/gif" });
    assert.deepEqual(detectImageFormat(gif89), { ext: "gif", mime: "image/gif" });
    assert.deepEqual(detectImageFormat(webp), { ext: "webp", mime: "image/webp" });

    // Reject SVG, plain text, BMP, empty, truncated headers
    assert.equal(detectImageFormat(new TextEncoder().encode("<svg></svg>")), null);
    assert.equal(detectImageFormat(new TextEncoder().encode("hello world")), null);
    assert.equal(detectImageFormat(new Uint8Array([0x42, 0x4d, 0x00, 0x00])), null); // BMP
    assert.equal(detectImageFormat(new Uint8Array(0)), null);
    assert.equal(detectImageFormat(new Uint8Array([0x89, 0x50, 0x4e, 0x47])), null); // truncated PNG
    assert.equal(
        detectImageFormat(new Uint8Array([0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x41, 0x56, 0x49, 0x20])),
        null,
    ); // RIFF AVI, not WEBP
    assert.equal(detectImageFormat(null), null);
});

test("extractClipboardImageFiles prioritizes plain text and extracts clipboard images when text/plain is empty", () => {
    const imgFile = { name: "screen.png", type: "image/png", size: 128 };
    const txtFile = { name: "notes.txt", type: "text/plain", size: 32 };

    // When text/plain is non-empty, return [] so xterm.js handles normal text paste.
    const textAndImgClip = {
        getData(mime) {
            return mime === "text/plain" ? "ls -la" : "";
        },
        items: [{ kind: "file", type: "image/png", getAsFile: () => imgFile }],
        files: [imgFile],
    };
    assert.deepEqual(extractClipboardImageFiles(textAndImgClip), []);

    // When text/plain is empty, extract image file(s) from items and ignore non-image files.
    const imageOnlyClip = {
        getData() {
            return "";
        },
        items: [
            { kind: "file", type: "text/plain", getAsFile: () => txtFile },
            { kind: "file", type: "image/png", getAsFile: () => imgFile },
        ],
    };
    assert.deepEqual(extractClipboardImageFiles(imageOnlyClip), [imgFile]);

    // Fallback to clipboardData.files when items is absent.
    const filesFallbackClip = {
        getData() {
            return "";
        },
        files: [txtFile, imgFile],
    };
    assert.deepEqual(extractClipboardImageFiles(filesFallbackClip), [imgFile]);
});

test("createAttachmentBatchTracker preserves order across out-of-order responses, surfaces errors without local filenames, and cancels on disconnect", () => {
    const completed = [];
    const errors = [];
    const cancelled = [];

    const tracker = createAttachmentBatchTracker({
        onComplete: (ev) => completed.push(ev),
        onError: (err) => errors.push(err),
        onCancel: (ev) => cancelled.push(ev),
    });

    // Out-of-order multi-image batch
    const batch1 = tracker.createBatch("tab-1", 2);
    assert.equal(batch1.requestIds.length, 2);
    assert.equal(tracker.hasPending(), true);

    // Second slot arrives before first slot
    assert.equal(
        tracker.handleUploaded({
            request_id: batch1.requestIds[1],
            tab_id: "tab-1",
            escaped_path: "'/tmp/dorat-paste/img 2.png'",
        }),
        true,
    );
    assert.equal(completed.length, 0);

    assert.equal(
        tracker.handleUploaded({
            request_id: batch1.requestIds[0],
            tab_id: "tab-1",
            escaped_path: "/tmp/dorat-paste/img1.png",
        }),
        true,
    );
    assert.equal(completed.length, 1);
    assert.equal(completed[0].tabId, "tab-1");
    assert.deepEqual(completed[0].escapedPaths, [
        "/tmp/dorat-paste/img1.png",
        "'/tmp/dorat-paste/img 2.png'",
    ]);
    assert.equal(completed[0].text, "/tmp/dorat-paste/img1.png '/tmp/dorat-paste/img 2.png'");
    assert.equal(tracker.hasPending(), false);

    // Failed upload triggers onError and never invokes onComplete
    const batch2 = tracker.createBatch("tab-1", 1);
    assert.equal(
        tracker.handleFailed({
            request_id: batch2.requestIds[0],
            tab_id: "tab-1",
            code: "too_large",
            message: "File too large",
        }),
        true,
    );
    assert.equal(completed.length, 1);
    assert.equal(errors.length, 1);
    assert.equal(errors[0].code, "too_large");

    // Disconnect cancels in-flight batch and ignores stale late responses
    const batch3 = tracker.createBatch("tab-2", 1);
    assert.equal(tracker.cancelAll("disconnected"), 1);
    assert.equal(cancelled.length, 1);
    assert.deepEqual(cancelled[0], { count: 1, reason: "disconnected" });
    assert.equal(tracker.hasPending(), false);
    assert.equal(
        tracker.handleUploaded({
            request_id: batch3.requestIds[0],
            tab_id: "tab-2",
            escaped_path: "/tmp/dorat-paste/stale.png",
        }),
        false,
    );
    assert.equal(completed.length, 1);
});

test("web/js/app.js and web/style.css wire capture-phase paste, #terminal-stage drop hint, and attachment protocol messages", () => {
    const dir = path.dirname(fileURLToPath(import.meta.url));
    const appSrc = fs.readFileSync(path.join(dir, "..", "js", "app.js"), "utf8");
    const cssSrc = fs.readFileSync(path.join(dir, "..", "style.css"), "utf8");

    assert.match(appSrc, /case\s+"attachment_uploaded"\s*:/);
    assert.match(appSrc, /case\s+"attachment_upload_failed"\s*:/);
    assert.match(appSrc, /max_attachment_bytes/);
    assert.match(appSrc, /attachment\.server_unsupported/);
    assert.match(appSrc, /attachment\.drop_hint/);
    assert.match(appSrc, /addEventListener\(\s*"paste"/);
    assert.match(cssSrc, /\.terminal-stage\.is-drop-active/);
    // P2-02 + P2-04: verify cumulative batch byte cap and connection-generation guard
    assert.equal(MAX_ATTACHMENT_BATCH_BYTES, 64 * 1024 * 1024);
    assert.match(appSrc, /MAX_ATTACHMENT_BATCH_BYTES/);
    assert.match(appSrc, /wsConnectionGen\s*!==\s*startConnGen/);
});
