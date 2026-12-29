use std::collections::BTreeMap;
use std::io::{Read, Write};

use bytes::{BufMut, Bytes, BytesMut};
use flate2::Compression;
use flate2::bufread::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::config::{
    Config, ConfigPatch, HistoryConfig, MAX_HISTORY_SCREEN_MAX_LINES,
    MAX_HISTORY_SHELL_MAX_ENTRIES, MAX_SCROLLBACK_MAX_BYTES, NotificationPolicy,
    NotificationsConfig, SshHostConfig, SshHostValidationError, TaskDetectionConfig, TaskFamily,
    validate_and_normalize_ssh_host,
};
use crate::theme::WebThemePayload;
use crate::workspace::{PaneRuntimeStatus, TabAgentStatus, TabId, TabMeta, Workspace, WorkspaceId};

pub const MAX_REMOTE_SSH_HOSTS: usize = 256;
pub const MAX_REMOTE_HOST_CONFIG_PATCHES: usize = 64;
pub const MAX_REMOTE_SHELL_PATH_BYTES: usize = 1024;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
pub const DEFAULT_REMOTE_PORT: u16 = 31577;
pub const MAX_TUNNEL_LOG_ENTRIES: usize = 40;
pub const WIRE_COMPRESS_THRESHOLD_BYTES: usize = 256;
pub const MAX_WIRE_BATCH_FRAMES: usize = 128;

pub const TAG_CONTROL_JSON: u8 = 0x01;
pub const TAG_PTY_INPUT: u8 = 0x02;
pub const TAG_PTY_OUTPUT: u8 = 0x03;
pub const TAG_PTY_RESIZE_EVENT: u8 = 0x04;
pub const TAG_SNAPSHOT_CHUNK: u8 = 0x05;
pub const TAG_FORMATTER_SYNC: u8 = 0x06;
pub const TAG_ATTACHMENT_UPLOAD: u8 = 0x07;
pub const TAG_COMPRESSED_DEFLATE: u8 = 0x80;
pub const TAG_FRAME_BATCH: u8 = 0x81;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("empty wire frame")]
    EmptyFrame,
    #[error("frame length {len} exceeds maximum {MAX_FRAME_LEN}")]
    FrameTooLarge { len: usize },
    #[error("unknown wire frame tag: 0x{0:02x}")]
    UnknownTag(u8),
    #[error("truncated wire frame: expected at least {expected} bytes, got {remaining}")]
    Truncated { expected: usize, remaining: usize },
    #[error("trailing bytes in fixed-length frame: {0} unexpected bytes")]
    TrailingBytes(usize),
    #[error("invalid utf-8 in wire frame: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("string field length {0} exceeds u16::MAX")]
    StringTooLong(usize),
    #[error("invalid snapshot phase byte: {0}")]
    InvalidSnapshotPhase(u8),
    #[error("control json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unexpected EOF while reading IPC frame")]
    UnexpectedEof,
    #[error("invalid wire batch frame count: {0} (expected 1..={MAX_WIRE_BATCH_FRAMES})")]
    InvalidBatchCount(usize),
    #[error("nested wire envelope tag 0x{0:02x} is not permitted")]
    NestedEnvelope(u8),
    #[error("invalid compressed frame uncompressed length: {0}")]
    InvalidCompressedLength(usize),
    #[error("decompressed length mismatch: expected {expected} bytes, got {actual}")]
    DecompressedLengthMismatch { expected: usize, actual: usize },
    #[error("wire packet compression/decompression failed: {0}")]
    DecompressionFailed(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    LocalDesktop,
    RemoteDesktop,
    Web,
}

impl ClientKind {
    pub fn is_desktop(self) -> bool {
        matches!(self, Self::LocalDesktop | Self::RemoteDesktop)
    }

    pub fn is_local(self) -> bool {
        matches!(self, Self::LocalDesktop)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResizeReason {
    DesktopFocus,
    DesktopTabSwitch,
    DesktopResize,
    WebInitialAttach,
    ManualFit,
}

impl ResizeReason {
    /// Enforces `ClientKind` authorization rules for PTY resize requests:
    /// Web clients may ONLY send `WebInitialAttach` or `ManualFit`.
    pub fn is_allowed_for(self, kind: ClientKind) -> bool {
        match kind {
            ClientKind::Web => matches!(self, Self::WebInitialAttach | Self::ManualFit),
            ClientKind::LocalDesktop | ClientKind::RemoteDesktop => {
                !matches!(self, Self::WebInitialAttach)
            }
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotPhase {
    Ready = 0,
    HistoryRecord = 1,
    Finish = 2,
}

impl TryFrom<u8> for SnapshotPhase {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Ready),
            1 => Ok(Self::HistoryRecord),
            2 => Ok(Self::Finish),
            other => Err(ProtocolError::InvalidSnapshotPhase(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabGridSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_w_px: u32,
    pub cell_h_px: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelStage {
    Provisioning,
    DiscoveringEdge,
    ConnectingQuic,
    Registering,
    Backoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelLogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelLogEntry {
    pub timestamp_secs: u64,
    pub level: TunnelLogLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelProvider {
    Cloudflare,
    TunnlGg,
    TunlOnline,
    LocalhostRun,
}

impl TunnelProvider {
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Cloudflare => "Cloudflare",
            Self::TunnlGg => "tunnl.gg",
            Self::TunlOnline => "tunl.online",
            Self::LocalhostRun => "localhost.run",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteTunnelState {
    #[default]
    Disabled,
    Connecting {
        stage: TunnelStage,
        progress_pct: u8,
        detail: String,
    },
    Connected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<TunnelProvider>,
        public_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edge_colo: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rtt_ms: Option<u32>,
    },
    Reconnecting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<TunnelProvider>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        public_url: Option<String>,
        stage: TunnelStage,
        progress_pct: u8,
        attempt: u32,
        last_error: String,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_in_secs: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireFrame {
    ControlJson(String),
    PtyInput {
        tab_id: TabId,
        data: Bytes,
    },
    PtyOutput {
        tab_id: TabId,
        seq: u64,
        data: Bytes,
    },
    PtyResizeEvent {
        tab_id: TabId,
        seq: u64,
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
    },
    SnapshotChunk {
        tab_id: TabId,
        sync_id: u64,
        snapshot_seq: u64,
        phase: SnapshotPhase,
        data: Bytes,
    },
    FormatterSync {
        tab_id: TabId,
        sync_id: u64,
        seq: u64,
        cols: u16,
        rows: u16,
        data: Bytes,
    },
    /// `[0x07][request_id: u64 LE][tab_id: str][filename_hint: str][raw_bytes...]`
    AttachmentUpload {
        request_id: u64,
        tab_id: TabId,
        filename_hint: String,
        data: Bytes,
    },
}

impl WireFrame {
    pub fn client_control(msg: &ClientControl) -> Result<Self, ProtocolError> {
        Ok(Self::ControlJson(serde_json::to_string(msg)?))
    }

    pub fn server_control(msg: &ServerControl) -> Result<Self, ProtocolError> {
        Ok(Self::ControlJson(serde_json::to_string(msg)?))
    }

    pub fn parse_client_control(&self) -> Result<Option<ClientControl>, ProtocolError> {
        match self {
            Self::ControlJson(json) => Ok(Some(serde_json::from_str(json)?)),
            _ => Ok(None),
        }
    }

    pub fn parse_server_control(&self) -> Result<Option<ServerControl>, ProtocolError> {
        match self {
            Self::ControlJson(json) => Ok(Some(serde_json::from_str(json)?)),
            _ => Ok(None),
        }
    }
}

fn put_str(buf: &mut BytesMut, s: &str) -> Result<(), ProtocolError> {
    let len = u16::try_from(s.len()).map_err(|_| ProtocolError::StringTooLong(s.len()))?;
    buf.put_u16_le(len);
    buf.put_slice(s.as_bytes());
    Ok(())
}

fn encode_frame_inner(frame: &WireFrame) -> Result<Bytes, ProtocolError> {
    match frame {
        WireFrame::ControlJson(json) => {
            let mut buf = BytesMut::with_capacity(1 + json.len());
            buf.put_u8(TAG_CONTROL_JSON);
            buf.put_slice(json.as_bytes());
            Ok(buf.freeze())
        }
        WireFrame::PtyInput { tab_id, data } => {
            let mut buf = BytesMut::with_capacity(1 + 2 + tab_id.len() + data.len());
            buf.put_u8(TAG_PTY_INPUT);
            put_str(&mut buf, tab_id)?;
            buf.put_slice(data);
            Ok(buf.freeze())
        }
        WireFrame::PtyOutput { tab_id, seq, data } => {
            let mut buf = BytesMut::with_capacity(1 + 2 + tab_id.len() + 8 + data.len());
            buf.put_u8(TAG_PTY_OUTPUT);
            put_str(&mut buf, tab_id)?;
            buf.put_u64_le(*seq);
            buf.put_slice(data);
            Ok(buf.freeze())
        }
        WireFrame::PtyResizeEvent {
            tab_id,
            seq,
            cols,
            rows,
            cell_w_px,
            cell_h_px,
        } => {
            let mut buf = BytesMut::with_capacity(1 + 2 + tab_id.len() + 8 + 2 + 2 + 4 + 4);
            buf.put_u8(TAG_PTY_RESIZE_EVENT);
            put_str(&mut buf, tab_id)?;
            buf.put_u64_le(*seq);
            buf.put_u16_le(*cols);
            buf.put_u16_le(*rows);
            buf.put_u32_le(*cell_w_px);
            buf.put_u32_le(*cell_h_px);
            Ok(buf.freeze())
        }
        WireFrame::SnapshotChunk {
            tab_id,
            sync_id,
            snapshot_seq,
            phase,
            data,
        } => {
            let mut buf = BytesMut::with_capacity(1 + 2 + tab_id.len() + 8 + 8 + 1 + data.len());
            buf.put_u8(TAG_SNAPSHOT_CHUNK);
            put_str(&mut buf, tab_id)?;
            buf.put_u64_le(*sync_id);
            buf.put_u64_le(*snapshot_seq);
            buf.put_u8(*phase as u8);
            buf.put_slice(data);
            Ok(buf.freeze())
        }
        WireFrame::FormatterSync {
            tab_id,
            sync_id,
            seq,
            cols,
            rows,
            data,
        } => {
            let mut buf = BytesMut::with_capacity(1 + 2 + tab_id.len() + 8 + 8 + 2 + 2 + data.len());
            buf.put_u8(TAG_FORMATTER_SYNC);
            put_str(&mut buf, tab_id)?;
            buf.put_u64_le(*sync_id);
            buf.put_u64_le(*seq);
            buf.put_u16_le(*cols);
            buf.put_u16_le(*rows);
            buf.put_slice(data);
            Ok(buf.freeze())
        }
        WireFrame::AttachmentUpload {
            request_id,
            tab_id,
            filename_hint,
            data,
        } => {
            let mut buf = BytesMut::with_capacity(
                1 + 8 + 2 + tab_id.len() + 2 + filename_hint.len() + data.len(),
            );
            buf.put_u8(TAG_ATTACHMENT_UPLOAD);
            buf.put_u64_le(*request_id);
            put_str(&mut buf, tab_id)?;
            put_str(&mut buf, filename_hint)?;
            buf.put_slice(data);
            Ok(buf.freeze())
        }
    }
}

/// Fallibly encodes a `WireFrame` into the locked binary layout, rejecting string fields
/// longer than `u16::MAX` or frames exceeding `MAX_FRAME_LEN`.
pub fn try_encode_frame(frame: &WireFrame) -> Result<Bytes, ProtocolError> {
    let bytes = encode_frame_inner(frame)?;
    if bytes.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len: bytes.len() });
    }
    Ok(bytes)
}

/// Encodes a `WireFrame` into the locked binary layout:
/// - Tag `0x01` (`ControlJson`): `[0x01][utf8_json_bytes...]`
/// - Tag `0x02` (`PtyInput`): `[0x02][tab_id: str][raw_bytes...]`
/// - Tag `0x03` (`PtyOutput`): `[0x03][tab_id: str][seq: u64 LE][raw_bytes...]`
/// - Tag `0x04` (`PtyResizeEvent`): `[0x04][tab_id: str][seq: u64 LE][cols: u16 LE][rows: u16 LE][cell_w_px: u32 LE][cell_h_px: u32 LE]`
/// - Tag `0x05` (`SnapshotChunk`): `[0x05][tab_id: str][sync_id: u64 LE][snapshot_seq: u64 LE][phase: u8][raw_bytes...]`
/// - Tag `0x06` (`FormatterSync`): `[0x06][tab_id: str][sync_id: u64 LE][seq: u64 LE][cols: u16 LE][rows: u16 LE][raw_bytes...]`
/// - Tag `0x07` (`AttachmentUpload`): `[0x07][request_id: u64 LE][tab_id: str][filename_hint: str][raw_bytes...]`
///
/// All integers are Little-Endian; `str` is `u16 LE len` + UTF-8 bytes.
pub fn encode_frame(frame: &WireFrame) -> Bytes {
    encode_frame_inner(frame).expect("WireFrame string field exceeds u16::MAX")
}

struct Cursor<'a> {
    buf: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtocolError> {
        if self.buf.len() < n {
            return Err(ProtocolError::Truncated {
                expected: n,
                remaining: self.buf.len(),
            });
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }

    fn read_u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    fn read_u16_le(&mut self) -> Result<u16, ProtocolError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32_le(&mut self) -> Result<u32, ProtocolError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64_le(&mut self) -> Result<u64, ProtocolError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_str(&mut self) -> Result<String, ProtocolError> {
        let len = self.read_u16_le()? as usize;
        let bytes = self.take(len)?;
        let s = std::str::from_utf8(bytes)?;
        Ok(s.to_owned())
    }

    fn rest(self) -> &'a [u8] {
        self.buf
    }
}

/// Decodes a raw `WireFrame` payload (without outer IPC length prefix).
pub fn decode_frame(input: &[u8]) -> Result<WireFrame, ProtocolError> {
    if input.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if input.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len: input.len() });
    }

    let mut cur = Cursor::new(input);
    let tag = cur.read_u8()?;

    match tag {
        TAG_CONTROL_JSON => {
            let s = std::str::from_utf8(cur.rest())?;
            Ok(WireFrame::ControlJson(s.to_owned()))
        }
        TAG_PTY_INPUT => {
            let tab_id = cur.read_str()?;
            let data = Bytes::copy_from_slice(cur.rest());
            Ok(WireFrame::PtyInput { tab_id, data })
        }
        TAG_PTY_OUTPUT => {
            let tab_id = cur.read_str()?;
            let seq = cur.read_u64_le()?;
            let data = Bytes::copy_from_slice(cur.rest());
            Ok(WireFrame::PtyOutput { tab_id, seq, data })
        }
        TAG_PTY_RESIZE_EVENT => {
            let tab_id = cur.read_str()?;
            let seq = cur.read_u64_le()?;
            let cols = cur.read_u16_le()?;
            let rows = cur.read_u16_le()?;
            let cell_w_px = cur.read_u32_le()?;
            let cell_h_px = cur.read_u32_le()?;
            let trailing = cur.rest();
            if !trailing.is_empty() {
                return Err(ProtocolError::TrailingBytes(trailing.len()));
            }
            Ok(WireFrame::PtyResizeEvent {
                tab_id,
                seq,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
            })
        }
        TAG_SNAPSHOT_CHUNK => {
            let tab_id = cur.read_str()?;
            let sync_id = cur.read_u64_le()?;
            let snapshot_seq = cur.read_u64_le()?;
            let phase = SnapshotPhase::try_from(cur.read_u8()?)?;
            let data = Bytes::copy_from_slice(cur.rest());
            Ok(WireFrame::SnapshotChunk {
                tab_id,
                sync_id,
                snapshot_seq,
                phase,
                data,
            })
        }
        TAG_FORMATTER_SYNC => {
            let tab_id = cur.read_str()?;
            let sync_id = cur.read_u64_le()?;
            let seq = cur.read_u64_le()?;
            let cols = cur.read_u16_le()?;
            let rows = cur.read_u16_le()?;
            let data = Bytes::copy_from_slice(cur.rest());
            Ok(WireFrame::FormatterSync {
                tab_id,
                sync_id,
                seq,
                cols,
                rows,
                data,
            })
        }
        TAG_ATTACHMENT_UPLOAD => {
            let request_id = cur.read_u64_le()?;
            let tab_id = cur.read_str()?;
            let filename_hint = cur.read_str()?;
            let data = Bytes::copy_from_slice(cur.rest());
            Ok(WireFrame::AttachmentUpload {
                request_id,
                tab_id,
                filename_hint,
                data,
            })
        }
        other => Err(ProtocolError::UnknownTag(other)),
    }
}

/// Encodes one or more `WireFrame`s into a single WebSocket binary packet:
/// - Single frame: raw encoded frame (`0x01..=0x06`)
/// - Multiple frames (`2..=MAX_WIRE_BATCH_FRAMES`): `TAG_FRAME_BATCH` (`0x81`) envelope
///   `[0x81][u16_le count]([u32_le frame_len][encoded_inner_frame]) * count`
/// - When `allow_compression` is true and raw payload is `>= WIRE_COMPRESS_THRESHOLD_BYTES`
///   bytes, wraps in `TAG_COMPRESSED_DEFLATE` (`0x80`) `[0x80][u32_le uncompressed_len][raw deflate]`
///   only if `compressed.len() + 5 + 16 < raw.len()`.
pub fn encode_wire_packet(
    frames: &[WireFrame],
    allow_compression: bool,
) -> Result<Bytes, ProtocolError> {
    if frames.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if frames.len() > MAX_WIRE_BATCH_FRAMES {
        return Err(ProtocolError::InvalidBatchCount(frames.len()));
    }

    let raw: Bytes = if frames.len() == 1 {
        try_encode_frame(&frames[0])?
    } else {
        let mut encoded_frames = Vec::with_capacity(frames.len());
        let mut total_len: usize = 1 + 2;
        for frame in frames {
            let encoded = try_encode_frame(frame)?;
            total_len = total_len
                .checked_add(4)
                .and_then(|n| n.checked_add(encoded.len()))
                .ok_or(ProtocolError::FrameTooLarge {
                    len: MAX_FRAME_LEN + 1,
                })?;
            if total_len > MAX_FRAME_LEN {
                return Err(ProtocolError::FrameTooLarge { len: total_len });
            }
            encoded_frames.push(encoded);
        }

        let mut buf = BytesMut::with_capacity(total_len);
        buf.put_u8(TAG_FRAME_BATCH);
        buf.put_u16_le(encoded_frames.len() as u16);
        for encoded in encoded_frames {
            buf.put_u32_le(encoded.len() as u32);
            buf.put_slice(&encoded);
        }
        buf.freeze()
    };

    if allow_compression && raw.len() >= WIRE_COMPRESS_THRESHOLD_BYTES {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        encoder
            .write_all(&raw)
            .map_err(|e| ProtocolError::DecompressionFailed(e.to_string()))?;
        let compressed = encoder
            .finish()
            .map_err(|e| ProtocolError::DecompressionFailed(e.to_string()))?;
        if compressed.len().saturating_add(5 + 16) < raw.len() {
            let mut out = BytesMut::with_capacity(5 + compressed.len());
            out.put_u8(TAG_COMPRESSED_DEFLATE);
            out.put_u32_le(raw.len() as u32);
            out.put_slice(&compressed);
            return Ok(out.freeze());
        }
    }

    Ok(raw)
}

fn decode_batch_payload(input: &[u8]) -> Result<Vec<WireFrame>, ProtocolError> {
    if input.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if input.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len: input.len() });
    }
    let mut cur = Cursor::new(input);
    let tag = cur.read_u8()?;
    debug_assert_eq!(tag, TAG_FRAME_BATCH);
    let count = cur.read_u16_le()? as usize;
    if count == 0 || count > MAX_WIRE_BATCH_FRAMES {
        return Err(ProtocolError::InvalidBatchCount(count));
    }

    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let frame_len = cur.read_u32_le()? as usize;
        if frame_len == 0 {
            return Err(ProtocolError::EmptyFrame);
        }
        if frame_len > MAX_FRAME_LEN {
            return Err(ProtocolError::FrameTooLarge { len: frame_len });
        }
        let inner = cur.take(frame_len)?;
        if matches!(inner[0], TAG_COMPRESSED_DEFLATE | TAG_FRAME_BATCH) {
            return Err(ProtocolError::NestedEnvelope(inner[0]));
        }
        out.push(decode_frame(inner)?);
    }

    let trailing = cur.rest();
    if !trailing.is_empty() {
        return Err(ProtocolError::TrailingBytes(trailing.len()));
    }
    Ok(out)
}

/// Decodes a wire packet that may be a single raw `WireFrame`, a `TAG_FRAME_BATCH` (`0x81`),
/// or a `TAG_COMPRESSED_DEFLATE` (`0x80`) wrapping either a single frame or a batch.
///
/// Strictly enforces zip-bomb bounds (`1..=MAX_FRAME_LEN`, exact inflated byte count via
/// `.take(uncompressed_len + 1)`), rejects nested `0x80`/`0x81`, rejects invalid batch counts,
/// and rejects trailing garbage bytes.
pub fn decode_wire_packet(bytes: &[u8]) -> Result<Vec<WireFrame>, ProtocolError> {
    if bytes.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if bytes.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len: bytes.len() });
    }

    match bytes[0] {
        TAG_COMPRESSED_DEFLATE => {
            let mut cur = Cursor::new(bytes);
            let _tag = cur.read_u8()?;
            let uncompressed_len = cur.read_u32_le()? as usize;
            if uncompressed_len == 0 {
                return Err(ProtocolError::InvalidCompressedLength(0));
            }
            if uncompressed_len > MAX_FRAME_LEN {
                return Err(ProtocolError::FrameTooLarge {
                    len: uncompressed_len,
                });
            }
            let compressed = cur.rest();
            if compressed.is_empty() {
                return Err(ProtocolError::Truncated {
                    expected: 1,
                    remaining: 0,
                });
            }

            let mut decoder = DeflateDecoder::new(compressed);
            let mut inflated = Vec::with_capacity(uncompressed_len.min(64 * 1024));
            {
                let mut limited = (&mut decoder).take((uncompressed_len as u64) + 1);
                limited
                    .read_to_end(&mut inflated)
                    .map_err(|e| ProtocolError::DecompressionFailed(e.to_string()))?;
            }
            if inflated.len() != uncompressed_len {
                return Err(ProtocolError::DecompressedLengthMismatch {
                    expected: uncompressed_len,
                    actual: inflated.len(),
                });
            }
            let consumed = decoder.total_in() as usize;
            if consumed < compressed.len() {
                return Err(ProtocolError::TrailingBytes(compressed.len() - consumed));
            }

            if inflated[0] == TAG_COMPRESSED_DEFLATE {
                return Err(ProtocolError::NestedEnvelope(TAG_COMPRESSED_DEFLATE));
            }
            if inflated[0] == TAG_FRAME_BATCH {
                decode_batch_payload(&inflated)
            } else {
                Ok(vec![decode_frame(&inflated)?])
            }
        }
        TAG_FRAME_BATCH => decode_batch_payload(bytes),
        _ => Ok(vec![decode_frame(bytes)?]),
    }
}

/// Writes an already-encoded `WireFrame` payload with a `u32 LE` length prefix onto an async IPC stream.
pub async fn write_ipc_bytes<W>(writer: &mut W, payload: &[u8]) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
{
    if payload.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if payload.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len: payload.len() });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge {
        len: payload.len(),
    })?;
    writer.write_all(&len_u32.to_le_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Encodes and writes a `WireFrame` with a `u32 LE` length prefix onto an async IPC stream.
pub async fn write_ipc_frame<W>(writer: &mut W, frame: &WireFrame) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
{
    let payload = try_encode_frame(frame)?;
    write_ipc_bytes(writer, &payload).await
}

/// Reads a single `u32 LE` length-prefixed `WireFrame` from an async IPC stream.
///
/// Returns `Ok(None)` on clean EOF at a frame boundary. Rejects frames exceeding
/// `MAX_FRAME_LEN` immediately from the 4-byte header before allocating the body buffer.
pub async fn read_ipc_frame<R>(reader: &mut R) -> Result<Option<WireFrame>, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        let n = reader.read(&mut len_buf[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(ProtocolError::UnexpectedEof);
        }
        read += n;
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(ProtocolError::EmptyFrame);
    }
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len });
    }

    let mut payload = vec![0u8; len];
    match reader.read_exact(&mut payload).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(ProtocolError::UnexpectedEof);
        }
        Err(e) => return Err(ProtocolError::Io(e)),
    }
    decode_frame(&payload).map(Some)
}

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T, S>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        match value {
            Some(inner) => inner.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientControl {
    Hello {
        protocol_version: u32,
        client_kind: ClientKind,
        #[serde(default)]
        vt_build_id: Option<String>,
        #[serde(default)]
        supports_snapshot: bool,
        #[serde(default)]
        dark: Option<bool>,
        #[serde(default)]
        supports_compression: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_attach_size: Option<TabGridSize>,
    },
    ListState,
    CreateWorkspace {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        color: String,
        #[serde(default)]
        icon: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        #[serde(default)]
        cell_w_px: Option<u32>,
        #[serde(default)]
        cell_h_px: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom_title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_command: Option<String>,
    },
    UpdateWorkspace {
        workspace_id: WorkspaceId,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "double_option"
        )]
        name: Option<Option<String>>,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        icon: Option<String>,
    },
    DeleteWorkspace {
        workspace_id: WorkspaceId,
    },
    CreateTab {
        workspace_id: WorkspaceId,
        #[serde(default)]
        source_tab_id: Option<TabId>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        #[serde(default)]
        cell_w_px: Option<u32>,
        #[serde(default)]
        cell_h_px: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom_title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_command: Option<String>,
    },
    CloseTab {
        tab_id: TabId,
    },
    ReopenClosedTab {
        #[serde(default)]
        workspace_id: Option<WorkspaceId>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        #[serde(default)]
        cell_w_px: Option<u32>,
        #[serde(default)]
        cell_h_px: Option<u32>,
    },
    RenameTab {
        tab_id: TabId,
        #[serde(default)]
        custom_title: Option<String>,
    },
    ReorderTab {
        workspace_id: WorkspaceId,
        tab_id: TabId,
        new_index: usize,
    },
    MoveTabToWorkspace {
        tab_id: TabId,
        target_workspace_id: WorkspaceId,
    },
    RestartTab {
        tab_id: TabId,
    },
    ClearScrollback {
        tab_id: TabId,
    },
    SoftResetTerminal {
        tab_id: TabId,
    },
    ResetTerminal {
        tab_id: TabId,
    },
    AttachTab {
        tab_id: TabId,
        #[serde(default)]
        last_seq: Option<u64>,
        #[serde(default)]
        prefer_snapshot: bool,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        #[serde(default)]
        cell_w_px: Option<u32>,
        #[serde(default)]
        cell_h_px: Option<u32>,
        #[serde(default)]
        reason: Option<ResizeReason>,
    },
    DetachTab {
        tab_id: TabId,
    },
    ResizeTab {
        tab_id: TabId,
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
        reason: ResizeReason,
    },
    SetFocus {
        #[serde(default)]
        tab_id: Option<TabId>,
        focused: bool,
    },
    SetAppearance {
        dark: bool,
    },
    QueryServerStatus,
    RetryRemoteTunnel,
    RequestNewLocalWindow,
    Ping {
        #[serde(default)]
        nonce: u64,
    },
    ClearHistoryCache,
    UpdateHostConfig {
        patches: Vec<RemoteHostConfigPatch>,
    },
    ShutdownServer,
}

/// Host-authoritative configuration snapshot synchronized from `dorat-server` to clients.
///
/// Covers all settings that execute or persist on the server host (SSH quick-connect hosts,
/// default shell, scrollback/history persistence, agent/task detection, and notification rules).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RemoteHostConfig {
    pub shell: Option<String>,
    pub scrollback_max_bytes: usize,
    pub high_output_threshold_bytes_per_sec: u64,
    pub history: HistoryConfig,
    pub notifications: NotificationsConfig,
    pub tasks: TaskDetectionConfig,
    pub ssh_hosts: Vec<SshHostConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_dir_display: Option<String>,
}

impl RemoteHostConfig {
    /// Extracts all host-authoritative settings from a loaded server [`Config`].
    pub fn from_config(cfg: &Config, history_dir_display: Option<String>) -> Self {
        Self {
            shell: cfg.shell.clone(),
            scrollback_max_bytes: cfg.scrollback_max_bytes,
            high_output_threshold_bytes_per_sec: cfg.high_output_threshold_bytes_per_sec,
            history: cfg.history.clone(),
            notifications: cfg.notifications.clone(),
            tasks: cfg.tasks.clone(),
            ssh_hosts: cfg.ssh_hosts.clone(),
            history_dir_display,
        }
    }

    /// Overlays host-authoritative fields onto a client's effective [`Config`] copy.
    pub fn apply_to_config(&self, target: &mut Config) {
        target.shell = self.shell.clone();
        target.scrollback_max_bytes = self.scrollback_max_bytes;
        target.high_output_threshold_bytes_per_sec = self.high_output_threshold_bytes_per_sec;
        target.history = self.history.clone();
        target.notifications = self.notifications.clone();
        target.tasks = self.tasks.clone();
        target.ssh_hosts = self.ssh_hosts.clone();
    }

    /// Applies a validated, normalized host-config patch in memory without clamping.
    pub fn apply_patch(&mut self, patch: &ValidatedHostConfigPatch) {
        match &patch.0 {
            RemoteHostConfigPatch::Shell(shell) => self.shell = shell.clone(),
            RemoteHostConfigPatch::ScrollbackMaxBytes(bytes) => {
                self.scrollback_max_bytes = *bytes;
            }
            RemoteHostConfigPatch::HistoryEnabled(en) => self.history.enabled = *en,
            RemoteHostConfigPatch::HistoryEncryptScrollback(en) => {
                self.history.encrypt_scrollback = *en;
            }
            RemoteHostConfigPatch::HistoryScreenMaxLines(lines) => {
                self.history.screen_max_lines = *lines;
            }
            RemoteHostConfigPatch::HistoryShellMaxEntries(entries) => {
                self.history.shell_max_entries = *entries;
            }
            RemoteHostConfigPatch::AgentNotificationPolicy(policy) => {
                self.notifications.agent_policy = *policy;
            }
            RemoteHostConfigPatch::TaskNotificationPolicy(policy) => {
                self.notifications.task_policy = *policy;
            }
            RemoteHostConfigPatch::IncludePromptSummary(include) => {
                self.notifications.include_prompt_summary = *include;
            }
            RemoteHostConfigPatch::TaskDetectionEnabled(en) => self.tasks.enabled = *en,
            RemoteHostConfigPatch::TaskFamilyEnabled { family, enabled } => {
                self.tasks.set_family_enabled(*family, *enabled);
            }
            RemoteHostConfigPatch::SshHosts(hosts) => self.ssh_hosts = hosts.clone(),
        }
    }
}

/// Sealed, validated and canonically normalized [`RemoteHostConfigPatch`].
///
/// Only constructible via [`RemoteHostConfigPatch::validate`] or
/// [`RemoteHostConfigPatch::validate_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHostConfigPatch(RemoteHostConfigPatch);

impl ValidatedHostConfigPatch {
    /// Converts this validated patch into a host-persistable [`ConfigPatch`].
    pub fn into_config_patch(self) -> ConfigPatch {
        match self.0 {
            RemoteHostConfigPatch::Shell(shell) => ConfigPatch::Shell(shell),
            RemoteHostConfigPatch::ScrollbackMaxBytes(bytes) => {
                ConfigPatch::ScrollbackMaxBytes(bytes)
            }
            RemoteHostConfigPatch::HistoryEnabled(v) => ConfigPatch::HistoryEnabled(v),
            RemoteHostConfigPatch::HistoryEncryptScrollback(v) => {
                ConfigPatch::HistoryEncryptScrollback(v)
            }
            RemoteHostConfigPatch::HistoryScreenMaxLines(lines) => {
                ConfigPatch::HistoryScreenMaxLines(lines)
            }
            RemoteHostConfigPatch::HistoryShellMaxEntries(entries) => {
                ConfigPatch::HistoryShellMaxEntries(entries)
            }
            RemoteHostConfigPatch::AgentNotificationPolicy(p) => {
                ConfigPatch::AgentNotificationPolicy(p)
            }
            RemoteHostConfigPatch::TaskNotificationPolicy(p) => {
                ConfigPatch::TaskNotificationPolicy(p)
            }
            RemoteHostConfigPatch::IncludePromptSummary(v) => ConfigPatch::IncludePromptSummary(v),
            RemoteHostConfigPatch::TaskDetectionEnabled(v) => ConfigPatch::TaskDetectionEnabled(v),
            RemoteHostConfigPatch::TaskFamilyEnabled { family, enabled } => {
                ConfigPatch::TaskFamilyEnabled(family, enabled)
            }
            RemoteHostConfigPatch::SshHosts(hosts) => ConfigPatch::SshHosts(hosts),
        }
    }

    /// Returns the normalized wire patch suitable for `ClientControl::UpdateHostConfig`.
    pub fn into_wire_patch(self) -> RemoteHostConfigPatch {
        self.0
    }
}

/// Typed validation failure for A-class [`RemoteHostConfigPatch`] values and batches.
///
/// `Display` reproduces the `v0.1.12` server `invalid_config` error strings byte for byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HostConfigPatchError {
    #[error("shell path exceeds maximum length ({MAX_REMOTE_SHELL_PATH_BYTES} bytes)")]
    ShellTooLong,
    #[error("shell path must not contain control characters")]
    ShellControlChars,
    #[error("scrollback_max_bytes exceeds maximum ({MAX_SCROLLBACK_MAX_BYTES})")]
    ScrollbackTooLarge,
    #[error("history.screen_max_lines exceeds maximum ({MAX_HISTORY_SCREEN_MAX_LINES})")]
    HistoryScreenLinesTooLarge,
    #[error("history.shell_max_entries exceeds maximum ({MAX_HISTORY_SHELL_MAX_ENTRIES})")]
    HistoryShellEntriesTooLarge,
    #[error("ssh_hosts exceeds maximum count ({MAX_REMOTE_SSH_HOSTS})")]
    TooManySshHosts,
    #[error("invalid ssh host entry: {0:?}")]
    InvalidSshHost(SshHostValidationError),
    #[error("UpdateHostConfig patch batch exceeds maximum ({MAX_REMOTE_HOST_CONFIG_PATCHES})")]
    BatchTooLarge,
}

/// Strict allowlist of host-authoritative settings that an authenticated desktop client may
/// mutate on a remote `dorat-server` via [`ClientControl::UpdateHostConfig`].
///
/// Security invariant: remote-access credentials/ports/listeners (`remote.*`), local client
/// appearance, and keybindings are intentionally excluded from this enum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RemoteHostConfigPatch {
    Shell(Option<String>),
    ScrollbackMaxBytes(usize),
    HistoryEnabled(bool),
    HistoryEncryptScrollback(bool),
    HistoryScreenMaxLines(usize),
    HistoryShellMaxEntries(usize),
    AgentNotificationPolicy(NotificationPolicy),
    TaskNotificationPolicy(NotificationPolicy),
    IncludePromptSummary(bool),
    TaskDetectionEnabled(bool),
    TaskFamilyEnabled { family: TaskFamily, enabled: bool },
    SshHosts(Vec<SshHostConfig>),
}

impl RemoteHostConfigPatch {
    /// Converts a host-authoritative [`ConfigPatch`] into a [`RemoteHostConfigPatch`].
    /// Returns `None` for client-local or local-server-only patches.
    pub fn from_config_patch(patch: &ConfigPatch) -> Option<Self> {
        match patch {
            ConfigPatch::Shell(v) => Some(Self::Shell(v.clone())),
            ConfigPatch::ScrollbackMaxBytes(v) => Some(Self::ScrollbackMaxBytes(*v)),
            ConfigPatch::HistoryEnabled(v) => Some(Self::HistoryEnabled(*v)),
            ConfigPatch::HistoryEncryptScrollback(v) => Some(Self::HistoryEncryptScrollback(*v)),
            ConfigPatch::HistoryScreenMaxLines(v) => Some(Self::HistoryScreenMaxLines(*v)),
            ConfigPatch::HistoryShellMaxEntries(v) => Some(Self::HistoryShellMaxEntries(*v)),
            ConfigPatch::AgentNotificationPolicy(v) => Some(Self::AgentNotificationPolicy(*v)),
            ConfigPatch::TaskNotificationPolicy(v) => Some(Self::TaskNotificationPolicy(*v)),
            ConfigPatch::IncludePromptSummary(v) => Some(Self::IncludePromptSummary(*v)),
            ConfigPatch::TaskDetectionEnabled(v) => Some(Self::TaskDetectionEnabled(*v)),
            ConfigPatch::TaskFamilyEnabled(family, enabled) => Some(Self::TaskFamilyEnabled {
                family: *family,
                enabled: *enabled,
            }),
            ConfigPatch::SshHosts(v) => Some(Self::SshHosts(v.clone())),
            _ => None,
        }
    }

    /// Validates and canonically normalizes this remote host-config patch.
    pub fn validate(self) -> Result<ValidatedHostConfigPatch, HostConfigPatchError> {
        let normalized = match self {
            Self::Shell(raw) => {
                let shell = match raw {
                    None => None,
                    Some(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else if trimmed.len() > MAX_REMOTE_SHELL_PATH_BYTES {
                            return Err(HostConfigPatchError::ShellTooLong);
                        } else if trimmed.chars().any(|c| c.is_control()) {
                            return Err(HostConfigPatchError::ShellControlChars);
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                };
                Self::Shell(shell)
            }
            Self::ScrollbackMaxBytes(bytes) => {
                if bytes > MAX_SCROLLBACK_MAX_BYTES {
                    return Err(HostConfigPatchError::ScrollbackTooLarge);
                }
                Self::ScrollbackMaxBytes(bytes)
            }
            Self::HistoryScreenMaxLines(lines) => {
                if lines > MAX_HISTORY_SCREEN_MAX_LINES {
                    return Err(HostConfigPatchError::HistoryScreenLinesTooLarge);
                }
                Self::HistoryScreenMaxLines(lines)
            }
            Self::HistoryShellMaxEntries(entries) => {
                if entries > MAX_HISTORY_SHELL_MAX_ENTRIES {
                    return Err(HostConfigPatchError::HistoryShellEntriesTooLarge);
                }
                Self::HistoryShellMaxEntries(entries)
            }
            Self::SshHosts(hosts) => {
                if hosts.len() > MAX_REMOTE_SSH_HOSTS {
                    return Err(HostConfigPatchError::TooManySshHosts);
                }
                let mut valid_hosts = Vec::with_capacity(hosts.len());
                for host in hosts {
                    let valid = validate_and_normalize_ssh_host(&host.title, &host.command)
                        .map_err(HostConfigPatchError::InvalidSshHost)?;
                    valid_hosts.push(valid);
                }
                Self::SshHosts(valid_hosts)
            }
            other => other,
        };
        Ok(ValidatedHostConfigPatch(normalized))
    }

    /// Validates and normalizes a batch of remote host-config patches, rejecting oversized
    /// batches and returning the first validation error.
    pub fn validate_batch(
        patches: Vec<Self>,
    ) -> Result<Vec<ValidatedHostConfigPatch>, HostConfigPatchError> {
        if patches.len() > MAX_REMOTE_HOST_CONFIG_PATCHES {
            return Err(HostConfigPatchError::BatchTooLarge);
        }
        patches.into_iter().map(Self::validate).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerControl {
    Welcome {
        protocol_version: u32,
        vt_build_id: String,
        server_version: String,
        server_pid: u32,
        #[serde(default)]
        server_instance_id: String,
        resize_pull_scrollback: bool,
        scrollback_max_bytes: usize,
        continuation_max_bytes: usize,
        is_local: bool,
        #[serde(default)]
        conpty_fallback: bool,
        client_id: u64,
        #[serde(default)]
        search_url_template: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_attached_tab_id: Option<TabId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_os: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_attachment_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme: Option<WebThemePayload>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_config: Option<Box<RemoteHostConfig>>,
    },
    StateSnapshot {
        workspaces: Vec<Workspace>,
        tabs: Vec<TabMeta>,
        #[serde(default)]
        tab_sizes: BTreeMap<TabId, TabGridSize>,
        #[serde(default)]
        active_workspace_id: Option<WorkspaceId>,
        #[serde(default)]
        closed_tab_count: usize,
    },
    TabResized {
        tab_id: TabId,
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
        seq: u64,
    },
    TabExited {
        tab_id: TabId,
        code: i32,
        #[serde(default)]
        signal: Option<String>,
        #[serde(default)]
        auto_closed: bool,
    },
    TabAttention {
        tab_id: TabId,
        attention: bool,
    },
    TabStatus {
        tab_id: TabId,
        status: TabAgentStatus,
        #[serde(default)]
        runtime_status: PaneRuntimeStatus,
    },
    DesktopNotification {
        tab_id: TabId,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
    },
    /// Unicast solely to the client that sent `ClientControl::ReopenClosedTab`.
    TabReopened {
        workspace_id: WorkspaceId,
        tab_id: TabId,
        #[serde(default)]
        closed_tab_count: usize,
    },
    /// Unicast solely to the client that sent `WireFrame::AttachmentUpload`.
    AttachmentUploaded {
        request_id: u64,
        tab_id: TabId,
        remote_path: String,
        escaped_path: String,
    },
    /// Unicast solely to the client that sent `WireFrame::AttachmentUpload`.
    AttachmentUploadFailed {
        request_id: u64,
        tab_id: TabId,
        code: String,
        message: String,
    },
    ClipboardWrite {
        tab_id: TabId,
        text: String,
    },
    ResyncRequired {
        tab_id: TabId,
        reason: String,
        #[serde(default)]
        oldest_available_seq: Option<u64>,
    },
    OpenNewWindow,
    ServerStatusReport {
        pid: u32,
        version: String,
        vt_build_id: String,
        workspace_count: usize,
        tab_count: usize,
        local_clients: usize,
        remote_clients: usize,
        remote_enabled: bool,
        #[serde(default)]
        remote_listen_addr: Option<String>,
        #[serde(default)]
        conpty_fallback: bool,
        #[serde(default)]
        uptime_secs: u64,
        #[serde(default)]
        remote_tunnel: RemoteTunnelState,
        #[serde(default)]
        remote_tunnel_logs: Vec<TunnelLogEntry>,
    },
    RemoteTunnelStatus {
        state: RemoteTunnelState,
        #[serde(default)]
        logs: Vec<TunnelLogEntry>,
    },
    /// Local-only notification when scrollback disk encryption persistence is fail-closed paused
    /// due to OS key store unavailability, or has recovered.
    HistoryEncryptionStatus {
        paused: bool,
    },
    Error {
        code: String,
        message: String,
    },
    Pong {
        #[serde(default)]
        nonce: u64,
    },
    /// Broadcast to connected remote clients immediately before the host daemon stops
    /// or disables Remote Access.
    ServerShuttingDown {
        #[serde(default)]
        reason: String,
    },
    /// Broadcast when the host terminal's resolved theme changes (e.g. config reload or
    /// OS appearance transition).
    ThemeChanged {
        theme: WebThemePayload,
    },
    /// Broadcast whenever host-authoritative configuration (SSH hosts, default shell,
    /// scrollback/history settings, task detection, or notification policies) changes.
    HostConfigChanged {
        config: RemoteHostConfig,
    },
}
