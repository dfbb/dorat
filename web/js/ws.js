/**
 * Binary wire frame codec & WebSocket client matching crates/dorat-core/src/protocol.rs byte-for-byte.
 *
 * WireFrame binary layout (Little-Endian; str = u16 LE byte length + UTF-8 bytes):
 * - 0x01 ControlJson:    [0x01][utf8_json_bytes...]
 * - 0x02 PtyInput:       [0x02][tab_id: str][raw_bytes...]
 * - 0x03 PtyOutput:      [0x03][tab_id: str][seq: u64 LE][raw_bytes...]
 * - 0x04 PtyResizeEvent: [0x04][tab_id: str][seq: u64 LE][cols: u16 LE][rows: u16 LE][cell_w_px: u32 LE][cell_h_px: u32 LE]
 * - 0x05 SnapshotChunk:  [0x05][tab_id: str][sync_id: u64 LE][snapshot_seq: u64 LE][phase: u8 (0|1|2)][raw_bytes...]
 * - 0x06 FormatterSync:  [0x06][tab_id: str][sync_id: u64 LE][seq: u64 LE][cols: u16 LE][rows: u16 LE][raw_bytes...]
 * - 0x07 AttachmentUpload: [0x07][request_id: u64 LE][tab_id: str][filename_hint: str][raw_bytes...]
 * - 0x80 CompressedDeflate: [0x80][uncompressed_len: u32 LE][raw_deflate_bytes...]
 * - 0x81 FrameBatch:     [0x81][count: u16 LE]([frame_len: u32 LE][encoded_inner_frame]) * count
 */

export const PROTOCOL_VERSION = 1;
export const MAX_FRAME_LEN = 16 * 1024 * 1024;
export const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
export const MAX_WIRE_BATCH_FRAMES = 128;

export const TAG_CONTROL_JSON = 0x01;
export const TAG_PTY_INPUT = 0x02;
export const TAG_PTY_OUTPUT = 0x03;
export const TAG_PTY_RESIZE_EVENT = 0x04;
export const TAG_SNAPSHOT_CHUNK = 0x05;
export const TAG_FORMATTER_SYNC = 0x06;
export const TAG_ATTACHMENT_UPLOAD = 0x07;
export const TAG_COMPRESSED_DEFLATE = 0x80;
export const TAG_FRAME_BATCH = 0x81;

const HEARTBEAT_BUFFERED_THRESHOLD_BYTES = 256 * 1024;

export const SNAPSHOT_PHASE = Object.freeze({
    READY: 0,
    HISTORY_RECORD: 1,
    FINISH: 2,
});

const U16_MAX = 0xffff;
const U32_MAX = 0xffffffff;
const U64_MAX = 0xffffffffffffffffn;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);

const textEncoder = new TextEncoder();
const textDecoderFatal = new TextDecoder("utf-8", { fatal: true });

function toUint8Array(input) {
    if (input == null) {
        return new Uint8Array(0);
    }
    if (input instanceof Uint8Array) {
        return input;
    }
    if (input instanceof ArrayBuffer) {
        return new Uint8Array(input);
    }
    if (ArrayBuffer.isView(input)) {
        return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    }
    if (typeof input === "string") {
        return textEncoder.encode(input);
    }
    throw new TypeError("expected Uint8Array, ArrayBuffer, TypedArray, or string");
}

function toBigU64(value, fieldName) {
    if (typeof value === "bigint") {
        if (value < 0n || value > U64_MAX) {
            throw new RangeError(`${fieldName} out of u64 range: ${value}`);
        }
        return value;
    }
    if (typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= Number.MAX_SAFE_INTEGER) {
        return BigInt(value);
    }
    throw new RangeError(`${fieldName} must be a non-negative integer or u64 BigInt`);
}

function fromBigU64(big) {
    return big <= MAX_SAFE_BIGINT ? Number(big) : big;
}

function assertU16(value, fieldName) {
    if (!Number.isInteger(value) || value < 0 || value > U16_MAX) {
        throw new RangeError(`${fieldName} out of u16 range: ${value}`);
    }
    return value;
}

function assertU32(value, fieldName) {
    if (!Number.isInteger(value) || value < 0 || value > U32_MAX) {
        throw new RangeError(`${fieldName} out of u32 range: ${value}`);
    }
    return value;
}

function encodeStr(str) {
    if (typeof str !== "string") {
        throw new TypeError("wire string field must be a string");
    }
    const bytes = textEncoder.encode(str);
    if (bytes.byteLength > U16_MAX) {
        throw new RangeError(`wire string length ${bytes.byteLength} exceeds u16::MAX`);
    }
    return bytes;
}

function assertMaxFrameLen(len) {
    if (len > MAX_FRAME_LEN) {
        throw new RangeError(`frame length ${len} exceeds MAX_FRAME_LEN (${MAX_FRAME_LEN})`);
    }
}

/**
 * Encode a WireFrame object into the locked binary layout.
 */
export function encodeWireFrame(frame) {
    if (!frame || typeof frame !== "object") {
        throw new TypeError("frame must be an object");
    }

    switch (frame.kind) {
        case "control": {
            const jsonStr = typeof frame.json === "string" ? frame.json : JSON.stringify(frame.message);
            const jsonBytes = textEncoder.encode(jsonStr);
            const total = 1 + jsonBytes.byteLength;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            out[0] = TAG_CONTROL_JSON;
            out.set(jsonBytes, 1);
            return out;
        }
        case "pty_input": {
            const tabBytes = encodeStr(frame.tab_id);
            const dataBytes = toUint8Array(frame.data);
            const total = 1 + 2 + tabBytes.byteLength + dataBytes.byteLength;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
            let off = 0;
            out[off++] = TAG_PTY_INPUT;
            view.setUint16(off, tabBytes.byteLength, true);
            off += 2;
            out.set(tabBytes, off);
            off += tabBytes.byteLength;
            out.set(dataBytes, off);
            return out;
        }
        case "pty_output": {
            const tabBytes = encodeStr(frame.tab_id);
            const seq = toBigU64(frame.seq, "seq");
            const dataBytes = toUint8Array(frame.data);
            const total = 1 + 2 + tabBytes.byteLength + 8 + dataBytes.byteLength;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
            let off = 0;
            out[off++] = TAG_PTY_OUTPUT;
            view.setUint16(off, tabBytes.byteLength, true);
            off += 2;
            out.set(tabBytes, off);
            off += tabBytes.byteLength;
            view.setBigUint64(off, seq, true);
            off += 8;
            out.set(dataBytes, off);
            return out;
        }
        case "pty_resize": {
            const tabBytes = encodeStr(frame.tab_id);
            const seq = toBigU64(frame.seq, "seq");
            const cols = assertU16(frame.cols, "cols");
            const rows = assertU16(frame.rows, "rows");
            const cellW = assertU32(frame.cell_w_px, "cell_w_px");
            const cellH = assertU32(frame.cell_h_px, "cell_h_px");
            const total = 1 + 2 + tabBytes.byteLength + 8 + 2 + 2 + 4 + 4;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
            let off = 0;
            out[off++] = TAG_PTY_RESIZE_EVENT;
            view.setUint16(off, tabBytes.byteLength, true);
            off += 2;
            out.set(tabBytes, off);
            off += tabBytes.byteLength;
            view.setBigUint64(off, seq, true);
            off += 8;
            view.setUint16(off, cols, true);
            off += 2;
            view.setUint16(off, rows, true);
            off += 2;
            view.setUint32(off, cellW, true);
            off += 4;
            view.setUint32(off, cellH, true);
            return out;
        }
        case "snapshot_chunk": {
            const tabBytes = encodeStr(frame.tab_id);
            const syncId = toBigU64(frame.sync_id, "sync_id");
            const snapshotSeq = toBigU64(frame.snapshot_seq, "snapshot_seq");
            const phase = frame.phase;
            if (
                phase !== SNAPSHOT_PHASE.READY &&
                phase !== SNAPSHOT_PHASE.HISTORY_RECORD &&
                phase !== SNAPSHOT_PHASE.FINISH
            ) {
                throw new RangeError(`invalid snapshot phase: ${phase}`);
            }
            const dataBytes = toUint8Array(frame.data);
            const total = 1 + 2 + tabBytes.byteLength + 8 + 8 + 1 + dataBytes.byteLength;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
            let off = 0;
            out[off++] = TAG_SNAPSHOT_CHUNK;
            view.setUint16(off, tabBytes.byteLength, true);
            off += 2;
            out.set(tabBytes, off);
            off += tabBytes.byteLength;
            view.setBigUint64(off, syncId, true);
            off += 8;
            view.setBigUint64(off, snapshotSeq, true);
            off += 8;
            out[off++] = phase;
            out.set(dataBytes, off);
            return out;
        }
        case "formatter_sync": {
            const tabBytes = encodeStr(frame.tab_id);
            const syncId = toBigU64(frame.sync_id, "sync_id");
            const seq = toBigU64(frame.seq, "seq");
            const cols = assertU16(frame.cols, "cols");
            const rows = assertU16(frame.rows, "rows");
            const dataBytes = toUint8Array(frame.data);
            const total = 1 + 2 + tabBytes.byteLength + 8 + 8 + 2 + 2 + dataBytes.byteLength;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
            let off = 0;
            out[off++] = TAG_FORMATTER_SYNC;
            view.setUint16(off, tabBytes.byteLength, true);
            off += 2;
            out.set(tabBytes, off);
            off += tabBytes.byteLength;
            view.setBigUint64(off, syncId, true);
            off += 8;
            view.setBigUint64(off, seq, true);
            off += 8;
            view.setUint16(off, cols, true);
            off += 2;
            view.setUint16(off, rows, true);
            off += 2;
            out.set(dataBytes, off);
            return out;
        }
        case "attachment_upload": {
            const requestId = toBigU64(frame.request_id, "request_id");
            const tabBytes = encodeStr(frame.tab_id);
            const hintBytes = encodeStr(frame.filename_hint ?? "");
            const dataBytes = toUint8Array(frame.data);
            const total =
                1 + 8 + 2 + tabBytes.byteLength + 2 + hintBytes.byteLength + dataBytes.byteLength;
            assertMaxFrameLen(total);
            const out = new Uint8Array(total);
            const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
            let off = 0;
            out[off++] = TAG_ATTACHMENT_UPLOAD;
            view.setBigUint64(off, requestId, true);
            off += 8;
            view.setUint16(off, tabBytes.byteLength, true);
            off += 2;
            out.set(tabBytes, off);
            off += tabBytes.byteLength;
            view.setUint16(off, hintBytes.byteLength, true);
            off += 2;
            out.set(hintBytes, off);
            off += hintBytes.byteLength;
            out.set(dataBytes, off);
            return out;
        }
        default:
            throw new Error(`unknown wire frame kind: ${frame.kind}`);
    }
}

export function encodeControlFrame(message) {
    return encodeWireFrame({ kind: "control", message });
}

export function encodePtyInputFrame(tabId, data) {
    return encodeWireFrame({ kind: "pty_input", tab_id: tabId, data: toUint8Array(data) });
}

export function encodeAttachmentUploadFrame(requestId, tabId, filenameHint, data) {
    return encodeWireFrame({
        kind: "attachment_upload",
        request_id: requestId,
        tab_id: tabId,
        filename_hint: filenameHint ?? "",
        data: toUint8Array(data),
    });
}

/**
 * Decode a raw WebSocket binary payload into a structured WireFrame object.
 */
export function decodeWireFrame(input) {
    const bytes = toUint8Array(input);
    if (bytes.byteLength === 0) {
        throw new Error("empty wire frame");
    }
    if (bytes.byteLength > MAX_FRAME_LEN) {
        throw new RangeError(`frame length ${bytes.byteLength} exceeds MAX_FRAME_LEN`);
    }

    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    let off = 0;

    function requireBytes(n) {
        const remaining = bytes.byteLength - off;
        if (remaining < n) {
            throw new Error(`truncated wire frame: expected ${n} bytes, got ${remaining}`);
        }
    }

    function readU8() {
        requireBytes(1);
        return bytes[off++];
    }

    function readU16Le() {
        requireBytes(2);
        const v = view.getUint16(off, true);
        off += 2;
        return v;
    }

    function readU32Le() {
        requireBytes(4);
        const v = view.getUint32(off, true);
        off += 4;
        return v;
    }

    function readU64Le() {
        requireBytes(8);
        const v = view.getBigUint64(off, true);
        off += 8;
        return fromBigU64(v);
    }

    function readStr() {
        const len = readU16Le();
        requireBytes(len);
        const slice = bytes.subarray(off, off + len);
        off += len;
        try {
            return textDecoderFatal.decode(slice);
        } catch (err) {
            throw new Error(`invalid UTF-8 in wire string: ${err.message}`);
        }
    }

    function restCopy() {
        return bytes.slice(off);
    }

    const tag = readU8();

    switch (tag) {
        case TAG_CONTROL_JSON: {
            let json;
            try {
                json = textDecoderFatal.decode(bytes.subarray(off));
            } catch (err) {
                throw new Error(`invalid UTF-8 in control json frame: ${err.message}`);
            }
            const message = JSON.parse(json);
            return { tag, kind: "control", json, message };
        }
        case TAG_PTY_INPUT: {
            const tab_id = readStr();
            const data = restCopy();
            return { tag, kind: "pty_input", tab_id, data };
        }
        case TAG_PTY_OUTPUT: {
            const tab_id = readStr();
            const seq = readU64Le();
            const data = restCopy();
            return { tag, kind: "pty_output", tab_id, seq, data };
        }
        case TAG_PTY_RESIZE_EVENT: {
            const tab_id = readStr();
            const seq = readU64Le();
            const cols = readU16Le();
            const rows = readU16Le();
            const cell_w_px = readU32Le();
            const cell_h_px = readU32Le();
            const trailing = bytes.byteLength - off;
            if (trailing > 0) {
                throw new Error(`trailing bytes in PtyResizeEvent frame: ${trailing}`);
            }
            return { tag, kind: "pty_resize", tab_id, seq, cols, rows, cell_w_px, cell_h_px };
        }
        case TAG_SNAPSHOT_CHUNK: {
            const tab_id = readStr();
            const sync_id = readU64Le();
            const snapshot_seq = readU64Le();
            const phase = readU8();
            if (
                phase !== SNAPSHOT_PHASE.READY &&
                phase !== SNAPSHOT_PHASE.HISTORY_RECORD &&
                phase !== SNAPSHOT_PHASE.FINISH
            ) {
                throw new Error(`invalid snapshot phase byte: ${phase}`);
            }
            const data = restCopy();
            return { tag, kind: "snapshot_chunk", tab_id, sync_id, snapshot_seq, phase, data };
        }
        case TAG_FORMATTER_SYNC: {
            const tab_id = readStr();
            const sync_id = readU64Le();
            const seq = readU64Le();
            const cols = readU16Le();
            const rows = readU16Le();
            const data = restCopy();
            return { tag, kind: "formatter_sync", tab_id, sync_id, seq, cols, rows, data };
        }
        case TAG_ATTACHMENT_UPLOAD: {
            const request_id = readU64Le();
            const tab_id = readStr();
            const filename_hint = readStr();
            const data = restCopy();
            return { tag, kind: "attachment_upload", request_id, tab_id, filename_hint, data };
        }
        default:
            throw new Error(`unknown wire frame tag: 0x${tag.toString(16).padStart(2, "0")}`);
    }
}

function decodeFrameBatch(bytes) {
    if (bytes.byteLength < 3) {
        throw new Error(
            `truncated frame batch header: expected at least 3 bytes, got ${bytes.byteLength}`,
        );
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const count = view.getUint16(1, true);
    if (count === 0) {
        throw new Error("empty frame batch: count must be >= 1");
    }
    if (count > MAX_WIRE_BATCH_FRAMES) {
        throw new RangeError(
            `frame batch count ${count} exceeds MAX_WIRE_BATCH_FRAMES (${MAX_WIRE_BATCH_FRAMES})`,
        );
    }

    const frames = [];
    let off = 3;
    for (let i = 0; i < count; i += 1) {
        if (bytes.byteLength - off < 4) {
            throw new Error(`truncated frame batch entry length at index ${i}`);
        }
        const frameLen = view.getUint32(off, true);
        off += 4;
        if (frameLen === 0) {
            throw new Error(`empty inner frame in batch at index ${i}`);
        }
        if (frameLen > MAX_FRAME_LEN) {
            throw new RangeError(
                `inner frame length ${frameLen} exceeds MAX_FRAME_LEN (${MAX_FRAME_LEN})`,
            );
        }
        if (frameLen > bytes.byteLength - off) {
            throw new Error(
                `truncated inner frame in batch at index ${i}: expected ${frameLen} bytes, got ${bytes.byteLength - off}`,
            );
        }
        const inner = bytes.subarray(off, off + frameLen);
        off += frameLen;
        if (inner[0] === TAG_COMPRESSED_DEFLATE || inner[0] === TAG_FRAME_BATCH) {
            throw new Error(
                `nested envelope tag 0x${inner[0].toString(16).padStart(2, "0")} is not allowed inside frame batch`,
            );
        }
        frames.push(decodeWireFrame(inner));
    }

    if (off !== bytes.byteLength) {
        throw new Error(`trailing bytes in frame batch: ${bytes.byteLength - off}`);
    }
    return frames;
}

async function decompressRawDeflateBounded(compressed, uncompressedLen) {
    if (typeof globalThis.DecompressionStream !== "function") {
        throw new Error("DecompressionStream is not available in this environment");
    }
    const ds = new globalThis.DecompressionStream("deflate-raw");
    const writer = ds.writable.getWriter();
    const reader = ds.readable.getReader();

    // Feed compressed bytes concurrently with reading to avoid backpressure deadlocks,
    // attaching .catch(() => {}) so cancelling the reader on a zip-bomb never leaks
    // an unhandled rejection.
    const writePromise = (async () => {
        try {
            await writer.write(compressed);
            await writer.close();
        } finally {
            try {
                writer.releaseLock();
            } catch {
                // Ignore lock release errors after stream cancellation/error.
            }
        }
    })();
    writePromise.catch(() => {});

    const chunks = [];
    let totalBytes = 0;
    try {
        while (true) {
            const { value, done } = await reader.read();
            if (done) {
                break;
            }
            if (!value || value.byteLength === 0) {
                continue;
            }
            totalBytes += value.byteLength;
            if (totalBytes > uncompressedLen || totalBytes > MAX_FRAME_LEN) {
                await reader.cancel("decompressed payload exceeded declared length").catch(() => {});
                throw new RangeError(
                    `decompressed payload exceeded declared uncompressed length (${uncompressedLen})`,
                );
            }
            chunks.push(value);
        }
        await writePromise;
    } catch (err) {
        await reader.cancel().catch(() => {});
        throw err;
    } finally {
        try {
            reader.releaseLock();
        } catch {
            // Ignore lock release errors.
        }
    }

    if (totalBytes !== uncompressedLen) {
        throw new Error(
            `decompressed length mismatch: expected ${uncompressedLen} bytes, got ${totalBytes}`,
        );
    }
    if (chunks.length === 1) {
        return chunks[0];
    }
    const out = new Uint8Array(totalBytes);
    let off = 0;
    for (const chunk of chunks) {
        out.set(chunk, off);
        off += chunk.byteLength;
    }
    return out;
}

/**
 * Synchronous fast-path wire packet decoder for uncompressed single frames and 0x81 batches.
 * Throws if given a 0x80 compressed packet (use `decodeWirePacket` instead).
 */
export function decodeWirePacketSync(input) {
    const bytes = toUint8Array(input);
    if (bytes.byteLength === 0) {
        throw new Error("empty wire frame");
    }
    if (bytes.byteLength > MAX_FRAME_LEN) {
        throw new RangeError(`frame length ${bytes.byteLength} exceeds MAX_FRAME_LEN`);
    }
    if (bytes[0] === TAG_COMPRESSED_DEFLATE) {
        throw new Error("compressed wire packet (0x80) requires async decodeWirePacket()");
    }
    if (bytes[0] === TAG_FRAME_BATCH) {
        return decodeFrameBatch(bytes);
    }
    return [decodeWireFrame(bytes)];
}

/**
 * Decode any WebSocket wire packet (single frame, 0x81 batch, or 0x80 raw-deflate envelope)
 * into an ordered array of decoded WireFrame objects.
 */
export async function decodeWirePacket(input) {
    const bytes = toUint8Array(input);
    if (bytes.byteLength === 0) {
        throw new Error("empty wire frame");
    }
    if (bytes.byteLength > MAX_FRAME_LEN) {
        throw new RangeError(`frame length ${bytes.byteLength} exceeds MAX_FRAME_LEN`);
    }
    if (bytes[0] !== TAG_COMPRESSED_DEFLATE) {
        return decodeWirePacketSync(bytes);
    }
    if (bytes.byteLength < 5) {
        throw new Error(
            `truncated compressed wire packet header: expected at least 5 bytes, got ${bytes.byteLength}`,
        );
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const uncompressedLen = view.getUint32(1, true);
    if (uncompressedLen === 0) {
        throw new RangeError("invalid compressed wire packet: uncompressed_len must be > 0");
    }
    if (uncompressedLen > MAX_FRAME_LEN) {
        throw new RangeError(
            `compressed wire packet uncompressed_len ${uncompressedLen} exceeds MAX_FRAME_LEN (${MAX_FRAME_LEN})`,
        );
    }
    if (bytes.byteLength === 5) {
        throw new Error("truncated compressed wire packet: empty deflate payload");
    }
    const inflated = await decompressRawDeflateBounded(bytes.subarray(5), uncompressedLen);
    if (inflated[0] === TAG_COMPRESSED_DEFLATE) {
        throw new Error("nested compressed wire packet (0x80) is not allowed");
    }
    if (inflated[0] === TAG_FRAME_BATCH) {
        return decodeFrameBatch(inflated);
    }
    return [decodeWireFrame(inflated)];
}

/**
 * Exponential backoff delay with ±20% jitter.
 */
export function computeBackoffMs(attempt, baseMs = 500, maxMs = 15000, randomFn = Math.random) {
    const exp = Math.min(maxMs, baseMs * Math.pow(2, Math.max(0, attempt)));
    const jitter = 0.8 + 0.4 * randomFn();
    return Math.max(10, Math.round(exp * jitter));
}

function defaultWsUrl() {
    const loc = globalThis.location;
    if (!loc) {
        return "ws://127.0.0.1:31577/ws";
    }
    const proto = loc.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${loc.host}/ws`;
}

function deriveWsUrlFromApiBase(apiBase) {
    if (typeof apiBase !== "string" || !apiBase.trim()) {
        return null;
    }
    try {
        const u = new URL(apiBase.trim());
        const wsProto = u.protocol === "https:" ? "wss:" : "ws:";
        return `${wsProto}//${u.host}/ws`;
    } catch {
        return null;
    }
}

function readBootstrapObject(explicitBootstrap) {
    if (explicitBootstrap && typeof explicitBootstrap === "object") {
        return explicitBootstrap;
    }
    const winBoot = globalThis.__DORAT_BOOTSTRAP__;
    if (winBoot && typeof winBoot === "object") {
        return winBoot;
    }
    return null;
}

function readBootstrapToken(boot, getSessionToken, staticToken) {
    if (typeof getSessionToken === "function") {
        const tok = getSessionToken();
        if (typeof tok === "string" && tok.length > 0) {
            return tok;
        }
    }
    if (typeof staticToken === "string" && staticToken.length > 0) {
        return staticToken;
    }
    if (boot) {
        if (typeof boot.getSessionToken === "function") {
            const tok = boot.getSessionToken();
            if (typeof tok === "string" && tok.length > 0) {
                return tok;
            }
        }
        if (typeof boot.sessionToken === "string" && boot.sessionToken.length > 0) {
            return boot.sessionToken;
        }
    }
    return null;
}

/**
 * Create a resilient binary WebSocket client for dorat's /ws endpoint.
 * Handles Hello handshake, ping/pong heartbeats, exponential-backoff auto-reconnect
 * with explicit `isReconnect` tracking, auth-loss detection, and optional fixed-URL
 * bootstrap resolution (`resolveConnection` / `window.__DORAT_BOOTSTRAP__`).
 */
export function createWsClient({
    url,
    WebSocketImpl = globalThis.WebSocket,
    getDark = () => true,
    baseReconnectMs = 500,
    maxReconnectMs = 15000,
    pingIntervalMs = 20000,
    pongTimeoutMs = 10000,
    sessionToken,
    getSessionToken,
    bootstrap,
    resolveConnection,
    onEndpointChange,
    checkAuth,
    onStatusChange,
    onWelcome,
    onControl,
    onFrame,
    onAuthLost,
    onError,
} = {}) {
    let ws = null;
    let status = "disconnected";
    let shouldReconnect = false;
    let everConnected = false;
    let currentConnIsReconnect = false;
    let reconnectAttempt = 0;
    let reconnectTimer = null;
    let pingTimer = null;
    let pongTimer = null;
    let pingNonce = 0;
    let generation = 0;

    function setStatus(next) {
        if (status === next) {
            return;
        }
        status = next;
        onStatusChange?.(status);
    }

    function clearTimers() {
        if (reconnectTimer !== null) {
            clearTimeout(reconnectTimer);
            reconnectTimer = null;
        }
        if (pingTimer !== null) {
            clearInterval(pingTimer);
            pingTimer = null;
        }
        if (pongTimer !== null) {
            clearTimeout(pongTimer);
            pongTimer = null;
        }
    }

    function clearHeartbeat() {
        if (pingTimer !== null) {
            clearInterval(pingTimer);
            pingTimer = null;
        }
        if (pongTimer !== null) {
            clearTimeout(pongTimer);
            pongTimer = null;
        }
    }

    function sendRaw(bytes) {
        if (!ws || ws.readyState !== (WebSocketImpl?.OPEN ?? 1)) {
            return false;
        }
        try {
            ws.send(bytes);
            return true;
        } catch (err) {
            onError?.(err);
            return false;
        }
    }

    function sendControl(message) {
        return sendRaw(encodeControlFrame(message));
    }

    function clearPongTimer() {
        if (pongTimer !== null) {
            clearTimeout(pongTimer);
            pongTimer = null;
        }
    }

    function sendPtyInput(tabId, data) {
        if (!tabId) {
            return false;
        }
        const payload = toUint8Array(data);
        if (payload.byteLength === 0) {
            return false;
        }
        return sendRaw(encodePtyInputFrame(tabId, payload));
    }

    function sendAttachmentUpload(requestId, tabId, filenameHint, data) {
        if (!tabId) {
            return false;
        }
        const payload = toUint8Array(data);
        if (payload.byteLength === 0) {
            return false;
        }
        return sendRaw(encodeAttachmentUploadFrame(requestId, tabId, filenameHint ?? "", payload));
    }

    function startHeartbeat(sock) {
        clearHeartbeat();
        if (!(pingIntervalMs > 0)) {
            return;
        }
        pingTimer = setInterval(() => {
            if (ws !== sock || sock.readyState !== (WebSocketImpl?.OPEN ?? 1)) {
                return;
            }
            const bufferedBeforePing = Number(sock.bufferedAmount) || 0;
            pingNonce += 1;
            sendControl({ type: "ping", nonce: pingNonce });
            if (bufferedBeforePing > HEARTBEAT_BUFFERED_THRESHOLD_BYTES) {
                clearPongTimer();
                return;
            }
            clearPongTimer();
            pongTimer = setTimeout(() => {
                pongTimer = null;
                if (ws === sock) {
                    try {
                        sock.close(4000, "pong timeout");
                    } catch {
                        // Ignore close errors.
                    }
                }
            }, pongTimeoutMs);
        }, pingIntervalMs);
    }

    async function handleUnexpectedClose(gen, closeEvent) {
        if (!shouldReconnect || gen !== generation) {
            return;
        }

        // Explicit policy/auth close codes or failed auth probe stop reconnect loops immediately.
        if (closeEvent?.code === 4401 || closeEvent?.code === 1008) {
            shouldReconnect = false;
            setStatus("disconnected");
            onAuthLost?.({ code: closeEvent?.code, reason: closeEvent?.reason ?? "" });
            return;
        }

        if (typeof checkAuth === "function") {
            try {
                const ok = await checkAuth();
                if (gen !== generation || !shouldReconnect) {
                    return;
                }
                if (ok === false) {
                    shouldReconnect = false;
                    setStatus("disconnected");
                    onAuthLost?.({ code: closeEvent?.code, reason: closeEvent?.reason ?? "" });
                    return;
                }
            } catch {
                // Network offline / transient proxy error -> proceed with backoff reconnect.
            }
        }

        scheduleReconnect(gen);
    }

    function scheduleReconnect(gen) {
        if (!shouldReconnect || gen !== generation) {
            return;
        }
        const delay = computeBackoffMs(reconnectAttempt, baseReconnectMs, maxReconnectMs);
        reconnectAttempt += 1;
        setStatus("reconnecting");
        reconnectTimer = setTimeout(() => {
            reconnectTimer = null;
            if (shouldReconnect && gen === generation) {
                openSocket();
            }
        }, delay);
    }

    function dispatchWireFrame(frame, isReconnect) {
        clearPongTimer();
        if (frame.kind === "control") {
            const msg = frame.message;
            if (msg?.type === "pong") {
                return;
            }
            if (msg?.type === "welcome") {
                everConnected = true;
                reconnectAttempt = 0;
                setStatus("connected");
                onWelcome?.(msg, { isReconnect });
                onControl?.(msg, { isReconnect });
                return;
            }
            onControl?.(msg, { isReconnect });
            return;
        }

        onFrame?.(frame);
    }

    function dispatchWireFrames(frames, isReconnect, isCurrent) {
        for (const frame of frames) {
            if (!isCurrent()) {
                return;
            }
            dispatchWireFrame(frame, isReconnect);
        }
    }

    function handleIncomingSyncBytes(rawBytes, isReconnect, isCurrent) {
        let frames;
        try {
            frames = decodeWirePacketSync(rawBytes);
        } catch (err) {
            onError?.(err);
            return;
        }
        dispatchWireFrames(frames, isReconnect, isCurrent);
    }

    function openSocketWithEndpoint(targetUrl, resolvedToken, gen, connIsReconnect) {
        const sock =
            typeof resolvedToken === "string" && resolvedToken.length > 0
                ? new WebSocketImpl(targetUrl, ["dorat.v1", `dorat.token.${resolvedToken}`])
                : new WebSocketImpl(targetUrl);
        sock.binaryType = "arraybuffer";
        ws = sock;

        const isCurrent = () => ws === sock && gen === generation;
        let decodeChain = Promise.resolve();
        let pendingAsyncFrames = 0;

        sock.addEventListener("open", () => {
            if (!isCurrent()) {
                return;
            }
            const hello = {
                type: "hello",
                protocol_version: PROTOCOL_VERSION,
                client_kind: "web",
                vt_build_id: "web-xterm",
                supports_snapshot: false,
                supports_compression: typeof globalThis.DecompressionStream === "function",
                dark: Boolean(getDark?.()),
            };
            sendControl(hello);
            startHeartbeat(sock);
        });

        sock.addEventListener("message", (ev) => {
            if (!isCurrent()) {
                return;
            }
            const data = ev?.data;
            if (data instanceof ArrayBuffer || ArrayBuffer.isView(data)) {
                const bytes = toUint8Array(data);
                const isCompressed =
                    bytes.byteLength > 0 && bytes[0] === TAG_COMPRESSED_DEFLATE;
                if (pendingAsyncFrames === 0 && !isCompressed) {
                    handleIncomingSyncBytes(bytes, connIsReconnect, isCurrent);
                    return;
                }
                pendingAsyncFrames += 1;
                decodeChain = decodeChain
                    .then(async () => {
                        if (!isCurrent()) {
                            return;
                        }
                        const frames = isCompressed
                            ? await decodeWirePacket(bytes)
                            : decodeWirePacketSync(bytes);
                        dispatchWireFrames(frames, connIsReconnect, isCurrent);
                    })
                    .catch((err) => {
                        if (isCurrent()) {
                            onError?.(err);
                        }
                    })
                    .finally(() => {
                        pendingAsyncFrames = Math.max(0, pendingAsyncFrames - 1);
                    });
            } else if (data && typeof data.arrayBuffer === "function") {
                let bufPromise;
                try {
                    bufPromise = Promise.resolve(data.arrayBuffer());
                } catch (err) {
                    bufPromise = Promise.reject(err);
                }
                // Prevent unhandled rejection before decodeChain attaches its handler.
                bufPromise.catch(() => {});
                pendingAsyncFrames += 1;
                decodeChain = decodeChain
                    .then(() => bufPromise)
                    .then(async (buf) => {
                        if (!isCurrent()) {
                            return;
                        }
                        const frames = await decodeWirePacket(buf);
                        dispatchWireFrames(frames, connIsReconnect, isCurrent);
                    })
                    .catch((err) => {
                        if (isCurrent()) {
                            onError?.(err);
                        }
                    })
                    .finally(() => {
                        pendingAsyncFrames = Math.max(0, pendingAsyncFrames - 1);
                    });
            }
        });

        sock.addEventListener("error", (err) => {
            if (!isCurrent()) {
                return;
            }
            onError?.(err);
        });

        sock.addEventListener("close", (ev) => {
            if (!isCurrent()) {
                return;
            }
            clearHeartbeat();
            const finalizeClose = () => {
                if (!isCurrent()) {
                    return;
                }
                ws = null;
                clearHeartbeat();
                if (!shouldReconnect) {
                    setStatus("disconnected");
                    return;
                }
                handleUnexpectedClose(gen, ev);
            };
            if (pendingAsyncFrames > 0) {
                decodeChain.then(finalizeClose, finalizeClose);
                return;
            }
            finalizeClose();
        });
    }

    function openSocket() {
        if (!WebSocketImpl) {
            throw new Error("WebSocket is not available in this environment");
        }
        clearTimers();
        const gen = ++generation;
        currentConnIsReconnect = everConnected;
        const connIsReconnect = currentConnIsReconnect;
        setStatus(connIsReconnect ? "reconnecting" : "connecting");

        const boot = readBootstrapObject(bootstrap);
        const resolver =
            typeof resolveConnection === "function"
                ? () => resolveConnection({ isReconnect: connIsReconnect })
                : typeof boot?.resolveEndpoint === "function"
                  ? () => boot.resolveEndpoint({ isReconnect: connIsReconnect })
                  : null;

        if (!resolver) {
            const fallbackUrl =
                typeof url === "function"
                    ? url()
                    : url || deriveWsUrlFromApiBase(boot?.apiBase) || defaultWsUrl();
            const fallbackToken = readBootstrapToken(boot, getSessionToken, sessionToken);
            openSocketWithEndpoint(fallbackUrl, fallbackToken, gen, connIsReconnect);
            return;
        }

        Promise.resolve()
            .then(() => resolver())
            .then((resolved) => {
                if (!shouldReconnect || gen !== generation) {
                    return;
                }
                const resolvedApiBase =
                    typeof resolved?.apiBase === "string" && resolved.apiBase.trim()
                        ? resolved.apiBase.trim().replace(/\/+$/, "")
                        : typeof boot?.apiBase === "string" && boot.apiBase.trim()
                          ? boot.apiBase.trim().replace(/\/+$/, "")
                          : null;
                const targetUrl =
                    (typeof resolved?.wsUrl === "string" && resolved.wsUrl.trim()) ||
                    deriveWsUrlFromApiBase(resolvedApiBase) ||
                    (typeof url === "function" ? url() : url || defaultWsUrl());
                const token =
                    (typeof resolved?.sessionToken === "string" && resolved.sessionToken.length > 0
                        ? resolved.sessionToken
                        : null) || readBootstrapToken(boot, getSessionToken, sessionToken);
                if (typeof onEndpointChange === "function") {
                    onEndpointChange({
                        wsUrl: targetUrl,
                        sessionToken: token,
                        apiBase: resolvedApiBase,
                    });
                }
                openSocketWithEndpoint(targetUrl, token, gen, connIsReconnect);
            })
            .catch((err) => {
                if (!shouldReconnect || gen !== generation) {
                    return;
                }
                if (err?.authError || err?.status === 401) {
                    shouldReconnect = false;
                    setStatus("disconnected");
                    onAuthLost?.({ code: 4401, reason: err?.message || "unauthorized" });
                    return;
                }
                onError?.(err);
                scheduleReconnect(gen);
            });
    }

    function connect() {
        shouldReconnect = true;
        everConnected = false;
        reconnectAttempt = 0;
        if (ws) {
            const old = ws;
            ws = null;
            generation += 1;
            clearTimers();
            try {
                old.close(1000, "reconnect");
            } catch {
                // Ignore.
            }
        }
        openSocket();
    }

    function reconnectNow() {
        shouldReconnect = true;
        reconnectAttempt = 0;
        if (ws) {
            const old = ws;
            ws = null;
            generation += 1;
            clearTimers();
            try {
                old.close(1000, "manual reconnect");
            } catch {
                // Ignore.
            }
        }
        openSocket();
    }

    function disconnect() {
        shouldReconnect = false;
        everConnected = false;
        reconnectAttempt = 0;
        generation += 1;
        clearTimers();
        if (ws) {
            const old = ws;
            ws = null;
            try {
                old.close(1000, "disconnect");
            } catch {
                // Ignore.
            }
        }
        setStatus("disconnected");
    }

    return {
        connect,
        reconnectNow,
        disconnect,
        getStatus: () => status,
        isConnected: () => status === "connected",
        sendControl,
        sendPtyInput,
        sendAttachmentUpload,
        attachTab(tabId, { lastSeq = null, preferSnapshot = false } = {}) {
            return sendControl({
                type: "attach_tab",
                tab_id: tabId,
                last_seq: lastSeq ?? null,
                prefer_snapshot: Boolean(preferSnapshot),
            });
        },
        detachTab(tabId) {
            return sendControl({
                type: "detach_tab",
                tab_id: tabId,
            });
        },
        resizeTab(tabId, { cols, rows, cell_w_px, cell_h_px, reason }) {
            return sendControl({
                type: "resize_tab",
                tab_id: tabId,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason,
            });
        },
        setFocus(tabId, focused) {
            return sendControl({
                type: "set_focus",
                tab_id: tabId ?? null,
                focused: Boolean(focused),
            });
        },
        setAppearance(dark) {
            return sendControl({
                type: "set_appearance",
                dark: Boolean(dark),
            });
        },
        ping() {
            pingNonce += 1;
            return sendControl({ type: "ping", nonce: pingNonce });
        },
    };
}
