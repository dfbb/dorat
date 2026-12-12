//! 100% safe-Rust Cap'n Proto wire codec for Cloudflare Quick Tunnel (`quic_metadata_protocol`,
//! `tunnelrpc`, and standard `rpc.capnp`).
//!
//! Zero `unsafe` code, zero `capnp::private::layout` usage, and zero build-time `capnp` CLI
//! dependency. Supports standard unpacked multi-segment stream framing, Struct / List (scalar,
//! pointer, composite) / Text / Data / Capability / Far (single + double-far) pointers, and
//! enforces a 64 MiB (`8_388_608` word) traversal budget plus nesting depth guard.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::TunnelError;

/// 6-byte magic signature identifying a Cloudflare QUIC data (request) stream.
pub const DATA_STREAM_PROTOCOL_SIGNATURE: [u8; 6] = [0x0A, 0x36, 0xCD, 0x12, 0xA1, 0x3E];
/// 6-byte magic signature identifying an edge-initiated Cloudflare QUIC RPC stream.
pub const RPC_STREAM_PROTOCOL_SIGNATURE: [u8; 6] = [0x52, 0xBB, 0x82, 0x5C, 0xDB, 0x65];
/// Per-stream data protocol version (`"01"`).
pub const PROTOCOL_V1: &[u8; 2] = b"01";

/// Cap'n Proto interface ID for `tunnelrpc.capnp::RegistrationServer`.
pub const REGISTRATION_SERVER_INTERFACE_ID: u64 = 0xf716_95ec_7fe8_5497;
/// Method ordinal for `RegistrationServer.registerConnection`.
pub const METHOD_REGISTER_CONNECTION: u16 = 0;
/// Method ordinal for `RegistrationServer.unregisterConnection`.
pub const METHOD_UNREGISTER_CONNECTION: u16 = 1;

/// Metadata key carrying HTTP request method.
pub const HTTP_METHOD_KEY: &str = "HttpMethod";
/// Metadata key carrying HTTP `Host` header value.
pub const HTTP_HOST_KEY: &str = "HttpHost";
/// Metadata key prefix for HTTP headers (`HttpHeader:<name>`).
pub const HTTP_HEADER_PREFIX: &str = "HttpHeader:";
/// Metadata key carrying decimal HTTP response status code.
pub const HTTP_STATUS_KEY: &str = "HttpStatus";

/// Traversal word limit matching Cap'n Proto's default 64 MiB security limit.
pub const MAX_TRAVERSAL_WORDS: usize = 8_388_608;
const MAX_SEGMENTS: usize = 512;
const MAX_NESTING_DEPTH: usize = 64;

/// `quic_metadata_protocol.capnp::ConnectionType`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionType {
    Http = 0,
    Websocket = 1,
    Tcp = 2,
}

impl ConnectionType {
    fn from_u16(v: u16) -> Result<Self, TunnelError> {
        match v {
            0 => Ok(Self::Http),
            1 => Ok(Self::Websocket),
            2 => Ok(Self::Tcp),
            other => Err(TunnelError::Capnp(format!(
                "unknown ConnectionType enum value {other}"
            ))),
        }
    }
}

/// `quic_metadata_protocol.capnp::ConnectRequest`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectRequest {
    pub dest: String,
    pub connection_type: ConnectionType,
    pub metadata: Vec<(String, String)>,
}

/// `quic_metadata_protocol.capnp::ConnectResponse`
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectResponse {
    /// Empty string on success (encoded as a NULL pointer on the wire, matching `cloudflared`).
    pub error: String,
    pub metadata: Vec<(String, String)>,
}

/// `tunnelrpc.capnp::TunnelAuth`
#[derive(Clone, PartialEq, Eq)]
pub struct TunnelAuth {
    pub account_tag: String,
    pub tunnel_secret: Vec<u8>,
}

impl std::fmt::Debug for TunnelAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelAuth")
            .field("account_tag", &self.account_tag)
            .field("tunnel_secret", &"[REDACTED]")
            .finish()
    }
}

/// `tunnelrpc.capnp::ClientInfo`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub client_id: Vec<u8>,
    pub features: Vec<String>,
    pub version: String,
    pub arch: String,
}

/// `tunnelrpc.capnp::ConnectionOptions`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionOptions {
    pub client: ClientInfo,
    pub origin_local_ip: Vec<u8>,
    pub replace_existing: bool,
    pub compression_quality: u8,
    pub num_previous_attempts: u8,
}

/// `tunnelrpc.capnp::RegistrationServer.registerConnection` params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterConnectionParams {
    pub auth: TunnelAuth,
    pub tunnel_id: Vec<u8>,
    pub conn_index: u8,
    pub options: ConnectionOptions,
}

/// `tunnelrpc.capnp::ConnectionError`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionError {
    pub cause: String,
    /// Retry delay advised by edge in nanoseconds.
    pub retry_after_ns: i64,
    pub should_retry: bool,
}

/// `tunnelrpc.capnp::ConnectionDetails`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionDetails {
    pub uuid: Vec<u8>,
    pub location_name: String,
    pub tunnel_is_remotely_managed: bool,
}

/// `tunnelrpc.capnp::ConnectionResponse`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionResponse {
    Error(ConnectionError),
    ConnectionDetails(ConnectionDetails),
}

/// `rpc.capnp::CapDescriptor` (relevant variants).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcCapDescriptor {
    None,
    SenderHosted(u32),
    SenderPromise(u32),
    ReceiverHosted(u32),
    Other(u16),
}

/// Decoded `rpc.capnp::Payload` metadata (capability table & content pointer kind).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcPayload {
    pub content_capability: Option<u32>,
    pub cap_table: Vec<RpcCapDescriptor>,
}

/// `rpc.capnp::Exception`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcException {
    pub reason: String,
    pub error_type: u16,
}

/// `rpc.capnp::Return` union body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcReturnKind {
    Results(RpcPayload),
    Exception(RpcException),
    Canceled,
    ResultsSentElsewhere,
    TakeFromOtherQuestion(u32),
    AcceptFromThirdParty,
    Unknown(u16),
}

/// `rpc.capnp::Return`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcReturn {
    pub answer_id: u32,
    pub release_param_caps: bool,
    pub kind: RpcReturnKind,
}

/// `rpc.capnp::Call` header fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcCall {
    pub question_id: u32,
    pub target_imported_cap: Option<u32>,
    pub interface_id: u64,
    pub method_id: u16,
    pub send_results_to: u16,
}

/// Top-level `rpc.capnp::Message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcMessage {
    Unimplemented,
    Abort(RpcException),
    Call(RpcCall),
    Return(RpcReturn),
    Finish {
        question_id: u32,
        release_result_caps: bool,
    },
    Resolve,
    Release {
        id: u32,
        reference_count: u32,
    },
    Bootstrap {
        question_id: u32,
    },
    Disembargo,
    Other(u16),
}

// ============================================================================
// Standard Unpacked Cap'n Proto Stream Framing
// ============================================================================

/// Reads a single unpacked Cap'n Proto framed message from `reader`, enforcing `max_bytes`.
pub async fn read_framed_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, TunnelError> {
    if max_bytes < 8 {
        return Err(TunnelError::Capnp("max_bytes too small for capnp header".into()));
    }

    let mut first_word = [0u8; 4];
    reader.read_exact(&mut first_word).await?;
    let seg_count_minus_1 = u32::from_le_bytes(first_word) as usize;
    let seg_count = seg_count_minus_1
        .checked_add(1)
        .filter(|&n| n <= MAX_SEGMENTS)
        .ok_or_else(|| {
            TunnelError::Capnp(format!(
                "invalid capnp segment count ({seg_count_minus_1} + 1)"
            ))
        })?;

    // Header layout: [seg_count - 1 : u32] [seg_words[0..seg_count] : u32] [optional 4B pad]
    let padding_u32 = usize::from(seg_count.is_multiple_of(2));
    let header_u32s = 1usize
        .checked_add(seg_count)
        .and_then(|n| n.checked_add(padding_u32))
        .ok_or_else(|| TunnelError::Capnp("capnp header size overflow".into()))?;
    let header_bytes = header_u32s
        .checked_mul(4)
        .ok_or_else(|| TunnelError::Capnp("capnp header byte size overflow".into()))?;
    if header_bytes > max_bytes {
        return Err(TunnelError::Capnp(format!(
            "capnp header size {header_bytes} exceeds limit {max_bytes}"
        )));
    }

    let mut header = vec![0u8; header_bytes];
    header[0..4].copy_from_slice(&first_word);
    reader.read_exact(&mut header[4..]).await?;

    let mut total_words: usize = 0;
    for i in 0..seg_count {
        let off = (1 + i) * 4;
        let seg_words =
            u32::from_le_bytes([header[off], header[off + 1], header[off + 2], header[off + 3]])
                as usize;
        total_words = total_words
            .checked_add(seg_words)
            .ok_or_else(|| TunnelError::Capnp("capnp total words overflow".into()))?;
    }

    let data_bytes = total_words
        .checked_mul(8)
        .ok_or_else(|| TunnelError::Capnp("capnp payload byte size overflow".into()))?;
    let total_bytes = header_bytes
        .checked_add(data_bytes)
        .ok_or_else(|| TunnelError::Capnp("capnp total frame size overflow".into()))?;
    if total_bytes > max_bytes {
        return Err(TunnelError::Capnp(format!(
            "capnp message size {total_bytes} exceeds limit {max_bytes}"
        )));
    }

    let mut msg = vec![0u8; total_bytes];
    msg[..header_bytes].copy_from_slice(&header);
    if data_bytes > 0 {
        reader.read_exact(&mut msg[header_bytes..]).await?;
    }
    Ok(msg)
}

/// Writes an already-framed unpacked Cap'n Proto message and flushes the stream.
pub async fn write_framed_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg_bytes: &[u8],
) -> Result<(), TunnelError> {
    writer.write_all(msg_bytes).await?;
    writer.flush().await?;
    Ok(())
}

// ============================================================================
// Safe Multi-Segment Reader
// ============================================================================

const MAX_METADATA_ENTRIES: usize = 1024;
const MAX_CAP_TABLE_ENTRIES: usize = 1024;

struct TraversalBudget {
    remaining_words: usize,
}

impl TraversalBudget {
    fn for_frame(frame_bytes: usize) -> Self {
        let limit_words = (frame_bytes / 8)
            .saturating_mul(8)
            .clamp(1024, MAX_TRAVERSAL_WORDS);
        Self {
            remaining_words: limit_words,
        }
    }

    fn charge(&mut self, words: usize) -> Result<(), TunnelError> {
        self.remaining_words = self
            .remaining_words
            .checked_sub(words)
            .ok_or_else(|| TunnelError::Capnp("capnp traversal word budget exceeded".into()))?;
        Ok(())
    }
}

struct WireMessage<'a> {
    segments: Vec<&'a [u8]>,
}

#[derive(Debug, Clone, Copy)]
struct StructRef {
    seg: usize,
    data_start: usize,
    data_words: usize,
    ptr_start: usize,
    ptr_words: usize,
}

impl StructRef {
    fn empty() -> Self {
        Self {
            seg: 0,
            data_start: 0,
            data_words: 0,
            ptr_start: 0,
            ptr_words: 0,
        }
    }

    fn read_u8(&self, msg: &WireMessage<'_>, byte_offset: usize) -> u8 {
        let data_bytes = self.data_words * 8;
        if byte_offset >= data_bytes {
            return 0;
        }
        let seg = msg.segments[self.seg];
        seg[self.data_start * 8 + byte_offset]
    }

    fn read_u16(&self, msg: &WireMessage<'_>, byte_offset: usize) -> u16 {
        let data_bytes = self.data_words * 8;
        if byte_offset + 2 > data_bytes {
            return 0;
        }
        let base = self.data_start * 8 + byte_offset;
        let seg = msg.segments[self.seg];
        u16::from_le_bytes([seg[base], seg[base + 1]])
    }

    fn read_u32(&self, msg: &WireMessage<'_>, byte_offset: usize) -> u32 {
        let data_bytes = self.data_words * 8;
        if byte_offset + 4 > data_bytes {
            return 0;
        }
        let base = self.data_start * 8 + byte_offset;
        let seg = msg.segments[self.seg];
        u32::from_le_bytes([seg[base], seg[base + 1], seg[base + 2], seg[base + 3]])
    }

    fn read_u64(&self, msg: &WireMessage<'_>, byte_offset: usize) -> u64 {
        let data_bytes = self.data_words * 8;
        if byte_offset + 8 > data_bytes {
            return 0;
        }
        let base = self.data_start * 8 + byte_offset;
        let seg = msg.segments[self.seg];
        u64::from_le_bytes([
            seg[base],
            seg[base + 1],
            seg[base + 2],
            seg[base + 3],
            seg[base + 4],
            seg[base + 5],
            seg[base + 6],
            seg[base + 7],
        ])
    }

    fn read_i64(&self, msg: &WireMessage<'_>, byte_offset: usize) -> i64 {
        self.read_u64(msg, byte_offset) as i64
    }

    fn read_bool(&self, msg: &WireMessage<'_>, bit_offset: usize) -> bool {
        let byte_offset = bit_offset / 8;
        let bit_mask = 1u8 << (bit_offset % 8);
        (self.read_u8(msg, byte_offset) & bit_mask) != 0
    }

    fn read_bool_xor(&self, msg: &WireMessage<'_>, bit_offset: usize, default_val: bool) -> bool {
        self.read_bool(msg, bit_offset) ^ default_val
    }

    fn resolve_ptr(
        &self,
        msg: &WireMessage<'_>,
        ptr_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
    ) -> Result<ResolvedPtr, TunnelError> {
        if ptr_idx >= self.ptr_words {
            return Ok(ResolvedPtr::Null);
        }
        msg.resolve_pointer(self.seg, self.ptr_start + ptr_idx, budget, depth)
    }

    fn read_struct(
        &self,
        msg: &WireMessage<'_>,
        ptr_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
    ) -> Result<StructRef, TunnelError> {
        match self.resolve_ptr(msg, ptr_idx, budget, depth)? {
            ResolvedPtr::Null => Ok(StructRef::empty()),
            ResolvedPtr::Struct(s) => Ok(s),
            other => Err(TunnelError::Capnp(format!(
                "expected struct pointer at slot {ptr_idx}, got {other:?}"
            ))),
        }
    }

    fn read_text(
        &self,
        msg: &WireMessage<'_>,
        ptr_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
    ) -> Result<String, TunnelError> {
        let resolved = self.resolve_ptr(msg, ptr_idx, budget, depth)?;
        msg.decode_text_from_ptr(resolved)
    }

    fn read_data(
        &self,
        msg: &WireMessage<'_>,
        ptr_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
    ) -> Result<Vec<u8>, TunnelError> {
        let resolved = self.resolve_ptr(msg, ptr_idx, budget, depth)?;
        msg.decode_data_from_ptr(resolved)
    }

    fn read_text_list(
        &self,
        msg: &WireMessage<'_>,
        ptr_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
    ) -> Result<Vec<String>, TunnelError> {
        match self.resolve_ptr(msg, ptr_idx, budget, depth)? {
            ResolvedPtr::Null => Ok(Vec::new()),
            ResolvedPtr::List {
                seg,
                start_word,
                elem_size: 6,
                count,
            } => {
                let mut items = Vec::with_capacity(count);
                for i in 0..count {
                    let item_ptr = msg.resolve_pointer(seg, start_word + i, budget, depth + 1)?;
                    items.push(msg.decode_text_from_ptr(item_ptr)?);
                }
                Ok(items)
            }
            other => Err(TunnelError::Capnp(format!(
                "expected pointer list for List(Text) at slot {ptr_idx}, got {other:?}"
            ))),
        }
    }

    fn read_composite_list(
        &self,
        msg: &WireMessage<'_>,
        ptr_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
        max_elems: usize,
    ) -> Result<Vec<StructRef>, TunnelError> {
        match self.resolve_ptr(msg, ptr_idx, budget, depth)? {
            ResolvedPtr::Null => Ok(Vec::new()),
            ResolvedPtr::CompositeList {
                seg,
                first_elem_word,
                count,
                data_words,
                ptr_words,
            } => {
                if count > max_elems {
                    return Err(TunnelError::Capnp(format!(
                        "composite list element count {count} exceeds limit {max_elems}"
                    )));
                }
                let stride = data_words + ptr_words;
                let mut out = Vec::with_capacity(count);
                for i in 0..count {
                    let base = first_elem_word + i * stride;
                    out.push(StructRef {
                        seg,
                        data_start: base,
                        data_words,
                        ptr_start: base + data_words,
                        ptr_words,
                    });
                }
                Ok(out)
            }
            ResolvedPtr::List { count: 0, .. } => Ok(Vec::new()),
            other => Err(TunnelError::Capnp(format!(
                "expected composite struct list at slot {ptr_idx}, got {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ResolvedPtr {
    Null,
    Struct(StructRef),
    List {
        seg: usize,
        start_word: usize,
        elem_size: u8,
        count: usize,
    },
    CompositeList {
        seg: usize,
        first_elem_word: usize,
        count: usize,
        data_words: usize,
        ptr_words: usize,
    },
    Capability(u32),
}

impl<'a> WireMessage<'a> {
    fn parse(framed: &'a [u8]) -> Result<Self, TunnelError> {
        if framed.len() < 8 {
            return Err(TunnelError::Capnp(
                "capnp message shorter than 8-byte header".into(),
            ));
        }
        let seg_count_minus_1 =
            u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
        let seg_count = seg_count_minus_1
            .checked_add(1)
            .filter(|&n| n <= MAX_SEGMENTS)
            .ok_or_else(|| TunnelError::Capnp("invalid capnp segment count".into()))?;
        let padding_u32 = usize::from(seg_count.is_multiple_of(2));
        let header_bytes = (1 + seg_count + padding_u32) * 4;
        if framed.len() < header_bytes {
            return Err(TunnelError::Capnp("truncated capnp segment table".into()));
        }

        let mut segments = Vec::with_capacity(seg_count);
        let mut cursor = header_bytes;
        for i in 0..seg_count {
            let off = (1 + i) * 4;
            let seg_words = u32::from_le_bytes([
                framed[off],
                framed[off + 1],
                framed[off + 2],
                framed[off + 3],
            ]) as usize;
            let seg_bytes = seg_words
                .checked_mul(8)
                .ok_or_else(|| TunnelError::Capnp("segment byte size overflow".into()))?;
            let end = cursor
                .checked_add(seg_bytes)
                .filter(|&e| e <= framed.len())
                .ok_or_else(|| TunnelError::Capnp("truncated capnp segment payload".into()))?;
            segments.push(&framed[cursor..end]);
            cursor = end;
        }
        if segments.is_empty() || segments[0].len() < 8 {
            return Err(TunnelError::Capnp(
                "capnp segment 0 missing root pointer word".into(),
            ));
        }

        Ok(Self { segments })
    }

    fn seg_word_count(&self, seg: usize) -> Result<usize, TunnelError> {
        self.segments
            .get(seg)
            .map(|s| s.len() / 8)
            .ok_or_else(|| TunnelError::Capnp(format!("segment index {seg} out of bounds")))
    }

    fn read_word(&self, seg: usize, word_idx: usize) -> Result<u64, TunnelError> {
        let slice = self
            .segments
            .get(seg)
            .ok_or_else(|| TunnelError::Capnp(format!("segment index {seg} out of bounds")))?;
        let byte_off = word_idx
            .checked_mul(8)
            .ok_or_else(|| TunnelError::Capnp("word offset overflow".into()))?;
        let _end = byte_off
            .checked_add(8)
            .filter(|&e| e <= slice.len())
            .ok_or_else(|| {
                TunnelError::Capnp(format!(
                    "word {word_idx} out of bounds in segment {seg} ({} words)",
                    slice.len() / 8
                ))
            })?;
        Ok(u64::from_le_bytes([
            slice[byte_off],
            slice[byte_off + 1],
            slice[byte_off + 2],
            slice[byte_off + 3],
            slice[byte_off + 4],
            slice[byte_off + 5],
            slice[byte_off + 6],
            slice[byte_off + 7],
        ]))
    }

    fn root_struct(&self, budget: &mut TraversalBudget) -> Result<StructRef, TunnelError> {
        match self.resolve_pointer(0, 0, budget, 0)? {
            ResolvedPtr::Null => Ok(StructRef::empty()),
            ResolvedPtr::Struct(s) => Ok(s),
            other => Err(TunnelError::Capnp(format!(
                "root pointer must be a struct, got {other:?}"
            ))),
        }
    }

    fn resolve_pointer(
        &self,
        seg: usize,
        ptr_word_idx: usize,
        budget: &mut TraversalBudget,
        depth: usize,
    ) -> Result<ResolvedPtr, TunnelError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(TunnelError::Capnp("capnp pointer nesting depth exceeded".into()));
        }
        let word = self.read_word(seg, ptr_word_idx)?;
        if word == 0 {
            return Ok(ResolvedPtr::Null);
        }

        let ptr_type = word & 0x3;
        if ptr_type == 2 {
            // Far pointer
            let double_far = ((word >> 2) & 1) != 0;
            let pad_offset = ((word >> 3) & 0x1fff_ffff) as usize;
            let target_seg = (word >> 32) as usize;
            let _ = self.seg_word_count(target_seg)?;

            if !double_far {
                budget.charge(1)?;
                let pad_word = self.read_word(target_seg, pad_offset)?;
                if (pad_word & 0x3) == 2 {
                    return Err(TunnelError::Capnp(
                        "far pointer landing pad cannot be another far pointer".into(),
                    ));
                }
                return self.resolve_non_far(target_seg, pad_offset, pad_word, None, budget);
            } else {
                budget.charge(2)?;
                let far_word = self.read_word(target_seg, pad_offset)?;
                let tag_word = self.read_word(target_seg, pad_offset + 1)?;
                if (far_word & 0x3) != 2 || ((far_word >> 2) & 1) != 0 {
                    return Err(TunnelError::Capnp(
                        "double-far landing pad word 0 must be a single-far pointer".into(),
                    ));
                }
                let content_offset = ((far_word >> 3) & 0x1fff_ffff) as usize;
                let content_seg = (far_word >> 32) as usize;
                let _ = self.seg_word_count(content_seg)?;
                if (tag_word & 0x3) == 2 {
                    return Err(TunnelError::Capnp(
                        "double-far tag word cannot be a far pointer".into(),
                    ));
                }
                if (tag_word & 0x3) != 3 && ((tag_word >> 2) & 0x3fff_ffff) != 0 {
                    return Err(TunnelError::Capnp(
                        "double-far tag word must have zero offset".into(),
                    ));
                }
                return self.resolve_non_far(
                    content_seg,
                    0,
                    tag_word,
                    Some(content_offset),
                    budget,
                );
            }
        }

        self.resolve_non_far(seg, ptr_word_idx, word, None, budget)
    }

    fn resolve_non_far(
        &self,
        seg: usize,
        ptr_word_idx: usize,
        word: u64,
        direct_target_word: Option<usize>,
        budget: &mut TraversalBudget,
    ) -> Result<ResolvedPtr, TunnelError> {
        if word == 0 {
            return Ok(ResolvedPtr::Null);
        }
        let seg_words = self.seg_word_count(seg)?;
        let ptr_type = word & 0x3;

        match ptr_type {
            0 => {
                // Struct pointer
                let target_word = match direct_target_word {
                    Some(w) => w,
                    None => compute_relative_target(ptr_word_idx, word)?,
                };
                let data_words = ((word >> 32) & 0xffff) as usize;
                let ptr_words = ((word >> 48) & 0xffff) as usize;
                let total = data_words
                    .checked_add(ptr_words)
                    .ok_or_else(|| TunnelError::Capnp("struct size overflow".into()))?;
                let end = target_word
                    .checked_add(total)
                    .ok_or_else(|| TunnelError::Capnp("struct bounds overflow".into()))?;
                if end > seg_words {
                    return Err(TunnelError::Capnp("struct target out of segment bounds".into()));
                }
                budget.charge(total.max(1))?;
                Ok(ResolvedPtr::Struct(StructRef {
                    seg,
                    data_start: target_word,
                    data_words,
                    ptr_start: target_word + data_words,
                    ptr_words,
                }))
            }
            1 => {
                // List pointer
                let target_word = match direct_target_word {
                    Some(w) => w,
                    None => compute_relative_target(ptr_word_idx, word)?,
                };
                let elem_size = ((word >> 32) & 0x7) as u8;
                let count_or_words = ((word >> 35) & 0x1fff_ffff) as usize;

                if elem_size == 7 {
                    // Composite list: target_word is the 1-word struct tag.
                    let content_words = count_or_words;
                    let tag_word = self.read_word(seg, target_word)?;
                    if (tag_word & 0x3) != 0 {
                        return Err(TunnelError::Capnp(
                            "composite list tag word must have struct tag (0)".into(),
                        ));
                    }
                    let elem_count = ((tag_word >> 2) & 0x3fff_ffff) as usize;
                    let data_words = ((tag_word >> 32) & 0xffff) as usize;
                    let ptr_words = ((tag_word >> 48) & 0xffff) as usize;
                    let stride = data_words
                        .checked_add(ptr_words)
                        .ok_or_else(|| TunnelError::Capnp("composite list stride overflow".into()))?;
                    let expected_words = elem_count
                        .checked_mul(stride)
                        .ok_or_else(|| TunnelError::Capnp("composite list word count overflow".into()))?;
                    if expected_words != content_words {
                        return Err(TunnelError::Capnp(format!(
                            "composite list word mismatch: {elem_count} * {stride} != {content_words}"
                        )));
                    }
                    let first_elem_word = target_word
                        .checked_add(1)
                        .ok_or_else(|| TunnelError::Capnp("composite list offset overflow".into()))?;
                    let end = first_elem_word
                        .checked_add(content_words)
                        .ok_or_else(|| TunnelError::Capnp("composite list end overflow".into()))?;
                    if end > seg_words {
                        return Err(TunnelError::Capnp(
                            "composite list extends past end of segment".into(),
                        ));
                    }
                    budget.charge(1usize.saturating_add(content_words).max(elem_count).max(1))?;
                    Ok(ResolvedPtr::CompositeList {
                        seg,
                        first_elem_word,
                        count: elem_count,
                        data_words,
                        ptr_words,
                    })
                } else {
                    let words = match elem_size {
                        0 => 0usize,
                        1 => count_or_words.div_ceil(64),
                        2 => count_or_words.div_ceil(8),
                        3 => count_or_words.div_ceil(4),
                        4 => count_or_words.div_ceil(2),
                        5 | 6 => count_or_words,
                        _ => unreachable!(),
                    };
                    let end = target_word
                        .checked_add(words)
                        .ok_or_else(|| TunnelError::Capnp("list bounds overflow".into()))?;
                    if end > seg_words {
                        return Err(TunnelError::Capnp("list extends past end of segment".into()));
                    }
                    let charge = if elem_size == 0 {
                        count_or_words.max(1)
                    } else {
                        words.max(1)
                    };
                    budget.charge(charge)?;
                    Ok(ResolvedPtr::List {
                        seg,
                        start_word: target_word,
                        elem_size,
                        count: count_or_words,
                    })
                }
            }
            3 => {
                // Other (Capability) pointer
                if ((word >> 2) & 0x3fff_ffff) != 0 {
                    return Err(TunnelError::Capnp(
                        "unknown non-capability 'other' pointer subtype".into(),
                    ));
                }
                let cap_idx = (word >> 32) as u32;
                Ok(ResolvedPtr::Capability(cap_idx))
            }
            _ => Err(TunnelError::Capnp("unexpected far pointer".into())),
        }
    }

    fn decode_text_from_ptr(&self, resolved: ResolvedPtr) -> Result<String, TunnelError> {
        match resolved {
            ResolvedPtr::Null => Ok(String::new()),
            ResolvedPtr::List {
                seg,
                start_word,
                elem_size: 2,
                count,
            } => {
                if count == 0 {
                    return Err(TunnelError::Capnp("text missing NUL terminator".into()));
                }
                let start_byte = start_word * 8;
                let bytes = &self.segments[seg][start_byte..start_byte + count];
                if bytes[count - 1] != 0 {
                    return Err(TunnelError::Capnp("text not NUL-terminated".into()));
                }
                let s = std::str::from_utf8(&bytes[..count - 1])
                    .map_err(|e| TunnelError::Capnp(format!("invalid UTF-8 in text field: {e}")))?;
                Ok(s.to_string())
            }
            other => Err(TunnelError::Capnp(format!(
                "expected byte list for Text, got {other:?}"
            ))),
        }
    }

    fn decode_data_from_ptr(&self, resolved: ResolvedPtr) -> Result<Vec<u8>, TunnelError> {
        match resolved {
            ResolvedPtr::Null => Ok(Vec::new()),
            ResolvedPtr::List {
                seg,
                start_word,
                elem_size: 2,
                count,
            } => {
                let start_byte = start_word * 8;
                Ok(self.segments[seg][start_byte..start_byte + count].to_vec())
            }
            other => Err(TunnelError::Capnp(format!(
                "expected byte list for Data, got {other:?}"
            ))),
        }
    }
}

fn compute_relative_target(ptr_word_idx: usize, word: u64) -> Result<usize, TunnelError> {
    // Sign-extend 30-bit offset stored in bits 2..32.
    let rel_offset = ((word as u32 as i32) >> 2) as isize;
    let base = (ptr_word_idx as isize)
        .checked_add(1)
        .and_then(|v| v.checked_add(rel_offset))
        .ok_or_else(|| TunnelError::Capnp("relative pointer offset overflow".into()))?;
    usize::try_from(base)
        .map_err(|_| TunnelError::Capnp("negative relative pointer target".into()))
}

// ============================================================================
// Safe Single-Segment Writer
// ============================================================================

struct WireBuilder {
    words: Vec<u64>,
}

#[derive(Clone, Copy)]
struct StructBuilder {
    data_start: usize,
    data_words: usize,
    ptr_start: usize,
    ptr_words: usize,
}

#[derive(Clone, Copy)]
struct CompositeListBuilder {
    first_elem_word: usize,
    elem_data_words: usize,
    elem_ptr_words: usize,
}

impl CompositeListBuilder {
    fn elem(&self, idx: usize) -> StructBuilder {
        let base = self.first_elem_word + idx * (self.elem_data_words + self.elem_ptr_words);
        StructBuilder {
            data_start: base,
            data_words: self.elem_data_words,
            ptr_start: base + self.elem_data_words,
            ptr_words: self.elem_ptr_words,
        }
    }
}

impl WireBuilder {
    fn new() -> Self {
        // Reserve word 0 for the root pointer.
        Self { words: vec![0u64] }
    }

    fn alloc_words(&mut self, count: usize) -> usize {
        let start = self.words.len();
        self.words.resize(start + count, 0u64);
        start
    }

    fn write_struct_ptr(
        &mut self,
        ptr_word_idx: usize,
        target_word: usize,
        data_words: u16,
        ptr_words: u16,
    ) {
        let offset_i32 = if data_words == 0 && ptr_words == 0 {
            // Non-null zero-sized struct uses offset = -1 so the word is not 0.
            -1i32
        } else {
            (target_word as isize - (ptr_word_idx as isize + 1)) as i32
        };
        let offset_bits = ((offset_i32 as u32) & 0x3fff_ffff) as u64;
        self.words[ptr_word_idx] =
            (offset_bits << 2) | ((data_words as u64) << 32) | ((ptr_words as u64) << 48);
    }

    fn write_list_ptr(
        &mut self,
        ptr_word_idx: usize,
        target_word: usize,
        elem_size: u8,
        count_or_words: usize,
    ) {
        let offset_i32 = (target_word as isize - (ptr_word_idx as isize + 1)) as i32;
        let offset_bits = ((offset_i32 as u32) & 0x3fff_ffff) as u64;
        self.words[ptr_word_idx] = 1u64
            | (offset_bits << 2)
            | (((elem_size & 0x7) as u64) << 32)
            | (((count_or_words as u64) & 0x1fff_ffff) << 35);
    }

    fn write_bytes_at(&mut self, start_word: usize, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            let word_idx = start_word + (i / 8);
            let shift = (i % 8) * 8;
            self.words[word_idx] |= (b as u64) << shift;
        }
    }

    fn init_root_struct(&mut self, data_words: u16, ptr_words: u16) -> StructBuilder {
        let total = data_words as usize + ptr_words as usize;
        let start = self.alloc_words(total);
        self.write_struct_ptr(0, start, data_words, ptr_words);
        StructBuilder {
            data_start: start,
            data_words: data_words as usize,
            ptr_start: start + data_words as usize,
            ptr_words: ptr_words as usize,
        }
    }

    fn write_text_at_ptr(&mut self, ptr_word_idx: usize, text: &str) {
        let raw = text.as_bytes();
        let byte_len = raw.len() + 1; // NUL-terminated
        let word_len = byte_len.div_ceil(8);
        let start = self.alloc_words(word_len);
        self.write_bytes_at(start, raw);
        // Trailing NUL byte is already 0 from zero-initialized alloc_words.
        self.write_list_ptr(ptr_word_idx, start, 2, byte_len);
    }

    fn write_data_at_ptr(&mut self, ptr_word_idx: usize, data: &[u8]) {
        let word_len = data.len().div_ceil(8);
        let start = self.alloc_words(word_len);
        self.write_bytes_at(start, data);
        self.write_list_ptr(ptr_word_idx, start, 2, data.len());
    }

    fn into_framed_bytes(self) -> Vec<u8> {
        let seg_words = self.words.len() as u32;
        let mut out = Vec::with_capacity(8 + self.words.len() * 8);
        // Single segment: num_segments - 1 = 0, seg0_words = seg_words (8B total = already aligned)
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&seg_words.to_le_bytes());
        for w in self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }
}

impl StructBuilder {
    fn set_u8(&self, b: &mut WireBuilder, byte_offset: usize, val: u8) {
        debug_assert!(byte_offset < self.data_words * 8);
        let word_idx = self.data_start + byte_offset / 8;
        let shift = (byte_offset % 8) * 8;
        b.words[word_idx] = (b.words[word_idx] & !(0xffu64 << shift)) | ((val as u64) << shift);
    }

    fn set_u16(&self, b: &mut WireBuilder, byte_offset: usize, val: u16) {
        debug_assert!(byte_offset + 2 <= self.data_words * 8);
        let word_idx = self.data_start + byte_offset / 8;
        let shift = (byte_offset % 8) * 8;
        b.words[word_idx] = (b.words[word_idx] & !(0xffffu64 << shift)) | ((val as u64) << shift);
    }

    fn set_u32(&self, b: &mut WireBuilder, byte_offset: usize, val: u32) {
        debug_assert!(byte_offset + 4 <= self.data_words * 8);
        let word_idx = self.data_start + byte_offset / 8;
        let shift = (byte_offset % 8) * 8;
        b.words[word_idx] =
            (b.words[word_idx] & !(0xffff_ffffu64 << shift)) | ((val as u64) << shift);
    }

    fn set_u64(&self, b: &mut WireBuilder, byte_offset: usize, val: u64) {
        debug_assert!(byte_offset.is_multiple_of(8) && byte_offset + 8 <= self.data_words * 8);
        let word_idx = self.data_start + byte_offset / 8;
        b.words[word_idx] = val;
    }

    fn set_i64(&self, b: &mut WireBuilder, byte_offset: usize, val: i64) {
        self.set_u64(b, byte_offset, val as u64);
    }

    fn set_bool(&self, b: &mut WireBuilder, bit_offset: usize, val: bool) {
        debug_assert!(bit_offset / 8 < self.data_words * 8);
        let word_idx = self.data_start + bit_offset / 64;
        let bit_in_word = bit_offset % 64;
        if val {
            b.words[word_idx] |= 1u64 << bit_in_word;
        } else {
            b.words[word_idx] &= !(1u64 << bit_in_word);
        }
    }

    fn set_bool_xor(&self, b: &mut WireBuilder, bit_offset: usize, val: bool, default_val: bool) {
        self.set_bool(b, bit_offset, val ^ default_val);
    }

    fn init_struct(
        &self,
        b: &mut WireBuilder,
        ptr_idx: usize,
        data_words: u16,
        ptr_words: u16,
    ) -> StructBuilder {
        debug_assert!(ptr_idx < self.ptr_words);
        let total = data_words as usize + ptr_words as usize;
        let start = b.alloc_words(total);
        b.write_struct_ptr(self.ptr_start + ptr_idx, start, data_words, ptr_words);
        StructBuilder {
            data_start: start,
            data_words: data_words as usize,
            ptr_start: start + data_words as usize,
            ptr_words: ptr_words as usize,
        }
    }

    fn set_text(&self, b: &mut WireBuilder, ptr_idx: usize, text: &str) {
        debug_assert!(ptr_idx < self.ptr_words);
        b.write_text_at_ptr(self.ptr_start + ptr_idx, text);
    }

    fn set_data(&self, b: &mut WireBuilder, ptr_idx: usize, data: &[u8]) {
        debug_assert!(ptr_idx < self.ptr_words);
        b.write_data_at_ptr(self.ptr_start + ptr_idx, data);
    }

    fn set_text_list(&self, b: &mut WireBuilder, ptr_idx: usize, items: &[String]) {
        debug_assert!(ptr_idx < self.ptr_words);
        let list_start = b.alloc_words(items.len());
        b.write_list_ptr(self.ptr_start + ptr_idx, list_start, 6, items.len());
        for (i, item) in items.iter().enumerate() {
            b.write_text_at_ptr(list_start + i, item);
        }
    }

    fn init_composite_list(
        &self,
        b: &mut WireBuilder,
        ptr_idx: usize,
        count: usize,
        elem_data_words: u16,
        elem_ptr_words: u16,
    ) -> CompositeListBuilder {
        debug_assert!(ptr_idx < self.ptr_words);
        let stride = elem_data_words as usize + elem_ptr_words as usize;
        let content_words = count * stride;
        let tag_word_idx = b.alloc_words(1 + content_words);
        // Tag word: struct tag (0), elem count in bits 2..32, elem data words, elem ptr words.
        b.words[tag_word_idx] = (((count as u64) & 0x3fff_ffff) << 2)
            | ((elem_data_words as u64) << 32)
            | ((elem_ptr_words as u64) << 48);
        b.write_list_ptr(self.ptr_start + ptr_idx, tag_word_idx, 7, content_words);
        CompositeListBuilder {
            first_elem_word: tag_word_idx + 1,
            elem_data_words: elem_data_words as usize,
            elem_ptr_words: elem_ptr_words as usize,
        }
    }

    fn set_capability(&self, b: &mut WireBuilder, ptr_idx: usize, cap_idx: u32) {
        debug_assert!(ptr_idx < self.ptr_words);
        b.words[self.ptr_start + ptr_idx] = 3u64 | ((cap_idx as u64) << 32);
    }
}

// ============================================================================
// `quic_metadata_protocol.capnp` Codecs
// ============================================================================

/// Encodes `ConnectRequest` (`data: 1, ptrs: 2`) into framed Cap'n Proto bytes.
pub fn encode_connect_request(req: &ConnectRequest) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let root = b.init_root_struct(1, 2);
    root.set_u16(&mut b, 0, req.connection_type as u16);
    root.set_text(&mut b, 0, &req.dest);
    let meta_list = root.init_composite_list(&mut b, 1, req.metadata.len(), 0, 2);
    for (idx, (key, val)) in req.metadata.iter().enumerate() {
        let elem = meta_list.elem(idx);
        elem.set_text(&mut b, 0, key);
        elem.set_text(&mut b, 1, val);
    }
    b.into_framed_bytes()
}

/// Decodes `ConnectRequest` from framed Cap'n Proto bytes.
pub fn decode_connect_request(bytes: &[u8]) -> Result<ConnectRequest, TunnelError> {
    let msg = WireMessage::parse(bytes)?;
    let mut budget = TraversalBudget::for_frame(bytes.len());
    let root = msg.root_struct(&mut budget)?;
    let connection_type = ConnectionType::from_u16(root.read_u16(&msg, 0))?;
    let dest = root.read_text(&msg, 0, &mut budget, 1)?;
    let raw_meta = root.read_composite_list(&msg, 1, &mut budget, 1, MAX_METADATA_ENTRIES)?;
    let mut metadata = Vec::with_capacity(raw_meta.len());
    for entry in raw_meta {
        let key = entry.read_text(&msg, 0, &mut budget, 2)?;
        let val = entry.read_text(&msg, 1, &mut budget, 2)?;
        metadata.push((key, val));
    }
    Ok(ConnectRequest {
        dest,
        connection_type,
        metadata,
    })
}

/// Encodes `ConnectResponse` (`data: 0, ptrs: 2`) into framed Cap'n Proto bytes.
///
/// Leaves `error` (`ptr[0]`) as a NULL pointer when `resp.error.is_empty()`, matching
/// `cloudflared`'s `ConnectResponse.ToPogs`.
pub fn encode_connect_response(resp: &ConnectResponse) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let root = b.init_root_struct(0, 2);
    if !resp.error.is_empty() {
        root.set_text(&mut b, 0, &resp.error);
    }
    let meta_list = root.init_composite_list(&mut b, 1, resp.metadata.len(), 0, 2);
    for (idx, (key, val)) in resp.metadata.iter().enumerate() {
        let elem = meta_list.elem(idx);
        elem.set_text(&mut b, 0, key);
        elem.set_text(&mut b, 1, val);
    }
    b.into_framed_bytes()
}

/// Decodes `ConnectResponse` from framed Cap'n Proto bytes.
pub fn decode_connect_response(bytes: &[u8]) -> Result<ConnectResponse, TunnelError> {
    let msg = WireMessage::parse(bytes)?;
    let mut budget = TraversalBudget::for_frame(bytes.len());
    let root = msg.root_struct(&mut budget)?;
    let error = root.read_text(&msg, 0, &mut budget, 1)?;
    let raw_meta = root.read_composite_list(&msg, 1, &mut budget, 1, MAX_METADATA_ENTRIES)?;
    let mut metadata = Vec::with_capacity(raw_meta.len());
    for entry in raw_meta {
        let key = entry.read_text(&msg, 0, &mut budget, 2)?;
        let val = entry.read_text(&msg, 1, &mut budget, 2)?;
        metadata.push((key, val));
    }
    Ok(ConnectResponse { error, metadata })
}

// ============================================================================
// `rpc.capnp` + `tunnelrpc.capnp` Codecs
// ============================================================================

/// Encodes `rpc::Message::bootstrap { questionId }`.
pub fn encode_bootstrap(question_id: u32) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 8); // bootstrap
    let boot = msg.init_struct(&mut b, 0, 1, 1);
    boot.set_u32(&mut b, 0, question_id);
    b.into_framed_bytes()
}

/// Encodes `rpc::Message::call` invoking `RegistrationServer.registerConnection` (`methodId = 0`).
pub fn encode_register_connection_call(
    question_id: u32,
    import_id: u32,
    auth: &TunnelAuth,
    tunnel_id: &[u8],
    conn_index: u8,
    options: &ConnectionOptions,
) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 2); // call

    let call = msg.init_struct(&mut b, 0, 3, 3);
    call.set_u32(&mut b, 0, question_id);
    call.set_u16(&mut b, 4, METHOD_REGISTER_CONNECTION);
    call.set_u16(&mut b, 6, 0); // sendResultsTo = caller
    call.set_u64(&mut b, 8, REGISTRATION_SERVER_INTERFACE_ID);

    // target = MessageTarget { importedCap(import_id) }
    let target = call.init_struct(&mut b, 0, 1, 1);
    target.set_u32(&mut b, 0, import_id);
    target.set_u16(&mut b, 4, 0); // importedCap

    // params = Payload { content: RegisterConnectionParams, capTable: null }
    let payload = call.init_struct(&mut b, 1, 0, 2);
    let params = payload.init_struct(&mut b, 0, 1, 3);
    params.set_u8(&mut b, 0, conn_index);

    // auth: TunnelAuth { accountTag @0, tunnelSecret @1 }
    let auth_s = params.init_struct(&mut b, 0, 0, 2);
    auth_s.set_text(&mut b, 0, &auth.account_tag);
    auth_s.set_data(&mut b, 1, &auth.tunnel_secret);

    // tunnelId: Data @ ptr[1]
    params.set_data(&mut b, 1, tunnel_id);

    // options: ConnectionOptions { data: 1, ptrs: 2 }
    let opts_s = params.init_struct(&mut b, 2, 1, 2);
    opts_s.set_bool(&mut b, 0, options.replace_existing);
    opts_s.set_u8(&mut b, 1, options.compression_quality);
    opts_s.set_u8(&mut b, 2, options.num_previous_attempts);

    // client: ClientInfo { data: 0, ptrs: 4 }
    let client_s = opts_s.init_struct(&mut b, 0, 0, 4);
    client_s.set_data(&mut b, 0, &options.client.client_id);
    client_s.set_text_list(&mut b, 1, &options.client.features);
    client_s.set_text(&mut b, 2, &options.client.version);
    client_s.set_text(&mut b, 3, &options.client.arch);

    // originLocalIp: Data @ ptr[1]
    opts_s.set_data(&mut b, 1, &options.origin_local_ip);

    b.into_framed_bytes()
}

/// Encodes `rpc::Message::call` invoking `RegistrationServer.unregisterConnection` (`methodId = 1`).
pub fn encode_unregister_connection_call(question_id: u32, import_id: u32) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 2); // call

    let call = msg.init_struct(&mut b, 0, 3, 3);
    call.set_u32(&mut b, 0, question_id);
    call.set_u16(&mut b, 4, METHOD_UNREGISTER_CONNECTION);
    call.set_u16(&mut b, 6, 0); // sendResultsTo = caller
    call.set_u64(&mut b, 8, REGISTRATION_SERVER_INTERFACE_ID);

    let target = call.init_struct(&mut b, 0, 1, 1);
    target.set_u32(&mut b, 0, import_id);
    target.set_u16(&mut b, 4, 0);

    let payload = call.init_struct(&mut b, 1, 0, 2);
    let _empty_params = payload.init_struct(&mut b, 0, 0, 0);

    b.into_framed_bytes()
}

/// Encodes `rpc::Message::finish { questionId, releaseResultCaps }`.
///
/// CRITICAL: `releaseResultCaps` has Cap'n Proto default `true`, so bit 32 is XOR-masked
/// with `true` on the wire (`false` -> wire bit 32 = `1`, `true` -> wire bit 32 = `0`).
pub fn encode_finish(question_id: u32, release_result_caps: bool) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 4); // finish
    let finish = msg.init_struct(&mut b, 0, 1, 0);
    finish.set_u32(&mut b, 0, question_id);
    finish.set_bool_xor(&mut b, 32, release_result_caps, true);
    b.into_framed_bytes()
}

/// Encodes `rpc::Message::release { id, referenceCount }`.
pub fn encode_release(id: u32, reference_count: u32) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 6); // release
    let release = msg.init_struct(&mut b, 0, 1, 0);
    release.set_u32(&mut b, 0, id);
    release.set_u32(&mut b, 4, reference_count);
    b.into_framed_bytes()
}

/// Encodes a server-side `rpc::Message::return` answering `Bootstrap` with `senderHosted(export_id)`.
pub fn encode_bootstrap_return(answer_id: u32, export_id: u32) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 3); // return

    let ret = msg.init_struct(&mut b, 0, 2, 1);
    ret.set_u32(&mut b, 0, answer_id);
    ret.set_bool_xor(&mut b, 32, true, true); // releaseParamCaps = true (wire 0)
    ret.set_u16(&mut b, 6, 0); // results

    let payload = ret.init_struct(&mut b, 0, 0, 2);
    payload.set_capability(&mut b, 0, 0);
    let caps = payload.init_composite_list(&mut b, 1, 1, 1, 1);
    let cap0 = caps.elem(0);
    cap0.set_u16(&mut b, 0, 1); // senderHosted
    cap0.set_u32(&mut b, 4, export_id);

    b.into_framed_bytes()
}

/// Encodes a server-side `rpc::Message::return` carrying `RegisterConnectionResults`.
pub fn encode_register_connection_return(answer_id: u32, resp: &ConnectionResponse) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 3); // return

    let ret = msg.init_struct(&mut b, 0, 2, 1);
    ret.set_u32(&mut b, 0, answer_id);
    ret.set_bool_xor(&mut b, 32, true, true);
    ret.set_u16(&mut b, 6, 0); // results

    let payload = ret.init_struct(&mut b, 0, 0, 2);
    let results = payload.init_struct(&mut b, 0, 0, 1);
    let conn_resp = results.init_struct(&mut b, 0, 1, 1);

    match resp {
        ConnectionResponse::Error(err) => {
            conn_resp.set_u16(&mut b, 0, 0); // error
            let err_s = conn_resp.init_struct(&mut b, 0, 2, 1);
            err_s.set_i64(&mut b, 0, err.retry_after_ns);
            err_s.set_bool(&mut b, 64, err.should_retry);
            err_s.set_text(&mut b, 0, &err.cause);
        }
        ConnectionResponse::ConnectionDetails(details) => {
            conn_resp.set_u16(&mut b, 0, 1); // connectionDetails
            let det_s = conn_resp.init_struct(&mut b, 0, 1, 2);
            det_s.set_bool(&mut b, 0, details.tunnel_is_remotely_managed);
            det_s.set_data(&mut b, 0, &details.uuid);
            det_s.set_text(&mut b, 1, &details.location_name);
        }
    }

    b.into_framed_bytes()
}

/// Encodes a server-side empty `rpc::Message::return` (e.g. for `unregisterConnection`).
pub fn encode_empty_return(answer_id: u32) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 3); // return

    let ret = msg.init_struct(&mut b, 0, 2, 1);
    ret.set_u32(&mut b, 0, answer_id);
    ret.set_bool_xor(&mut b, 32, true, true);
    ret.set_u16(&mut b, 6, 0); // results

    let payload = ret.init_struct(&mut b, 0, 0, 2);
    let _empty = payload.init_struct(&mut b, 0, 0, 0);

    b.into_framed_bytes()
}

/// Encodes a server-side `rpc::Message::return` carrying an `Exception`.
pub fn encode_exception_return(answer_id: u32, reason: &str, error_type: u16) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 3); // return

    let ret = msg.init_struct(&mut b, 0, 2, 1);
    ret.set_u32(&mut b, 0, answer_id);
    ret.set_bool_xor(&mut b, 32, true, true);
    ret.set_u16(&mut b, 6, 1); // exception

    let exc = ret.init_struct(&mut b, 0, 1, 1);
    exc.set_u16(&mut b, 4, error_type);
    exc.set_text(&mut b, 0, reason);

    b.into_framed_bytes()
}

/// Encodes `rpc::Message::abort` carrying an `Exception`.
pub fn encode_abort(reason: &str, error_type: u16) -> Vec<u8> {
    let mut b = WireBuilder::new();
    let msg = b.init_root_struct(1, 1);
    msg.set_u16(&mut b, 0, 1); // abort

    let exc = msg.init_struct(&mut b, 0, 1, 1);
    exc.set_u16(&mut b, 4, error_type);
    exc.set_text(&mut b, 0, reason);

    b.into_framed_bytes()
}

/// Decodes a top-level `rpc::Message` from framed Cap'n Proto bytes.
pub fn decode_rpc_message(bytes: &[u8]) -> Result<RpcMessage, TunnelError> {
    let msg = WireMessage::parse(bytes)?;
    let mut budget = TraversalBudget::for_frame(bytes.len());
    let root = msg.root_struct(&mut budget)?;
    let tag = root.read_u16(&msg, 0);

    match tag {
        0 => Ok(RpcMessage::Unimplemented),
        1 => {
            let exc = root.read_struct(&msg, 0, &mut budget, 1)?;
            Ok(RpcMessage::Abort(decode_exception(&msg, exc, &mut budget, 2)?))
        }
        2 => {
            let call = root.read_struct(&msg, 0, &mut budget, 1)?;
            let question_id = call.read_u32(&msg, 0);
            let method_id = call.read_u16(&msg, 4);
            let send_results_to = call.read_u16(&msg, 6);
            let interface_id = call.read_u64(&msg, 8);
            let target = call.read_struct(&msg, 0, &mut budget, 2)?;
            let target_tag = target.read_u16(&msg, 4);
            let target_imported_cap = if target_tag == 0 {
                Some(target.read_u32(&msg, 0))
            } else {
                None
            };
            Ok(RpcMessage::Call(RpcCall {
                question_id,
                target_imported_cap,
                interface_id,
                method_id,
                send_results_to,
            }))
        }
        3 => {
            let ret = root.read_struct(&msg, 0, &mut budget, 1)?;
            let answer_id = ret.read_u32(&msg, 0);
            let release_param_caps = ret.read_bool_xor(&msg, 32, true);
            let ret_tag = ret.read_u16(&msg, 6);
            let kind = match ret_tag {
                0 => {
                    let payload = ret.read_struct(&msg, 0, &mut budget, 2)?;
                    let content_capability = match payload.resolve_ptr(&msg, 0, &mut budget, 3)? {
                        ResolvedPtr::Capability(idx) => Some(idx),
                        _ => None,
                    };
                    let raw_caps = payload.read_composite_list(
                        &msg,
                        1,
                        &mut budget,
                        3,
                        MAX_CAP_TABLE_ENTRIES,
                    )?;
                    let mut cap_table = Vec::with_capacity(raw_caps.len());
                    for cap in raw_caps {
                        let cap_tag = cap.read_u16(&msg, 0);
                        let desc = match cap_tag {
                            0 => RpcCapDescriptor::None,
                            1 => RpcCapDescriptor::SenderHosted(cap.read_u32(&msg, 4)),
                            2 => RpcCapDescriptor::SenderPromise(cap.read_u32(&msg, 4)),
                            3 => RpcCapDescriptor::ReceiverHosted(cap.read_u32(&msg, 4)),
                            other => RpcCapDescriptor::Other(other),
                        };
                        cap_table.push(desc);
                    }
                    RpcReturnKind::Results(RpcPayload {
                        content_capability,
                        cap_table,
                    })
                }
                1 => {
                    let exc = ret.read_struct(&msg, 0, &mut budget, 2)?;
                    RpcReturnKind::Exception(decode_exception(&msg, exc, &mut budget, 3)?)
                }
                2 => RpcReturnKind::Canceled,
                3 => RpcReturnKind::ResultsSentElsewhere,
                4 => RpcReturnKind::TakeFromOtherQuestion(ret.read_u32(&msg, 8)),
                5 => RpcReturnKind::AcceptFromThirdParty,
                other => RpcReturnKind::Unknown(other),
            };
            Ok(RpcMessage::Return(RpcReturn {
                answer_id,
                release_param_caps,
                kind,
            }))
        }
        4 => {
            let finish = root.read_struct(&msg, 0, &mut budget, 1)?;
            let question_id = finish.read_u32(&msg, 0);
            let release_result_caps = finish.read_bool_xor(&msg, 32, true);
            Ok(RpcMessage::Finish {
                question_id,
                release_result_caps,
            })
        }
        5 => Ok(RpcMessage::Resolve),
        6 => {
            let rel = root.read_struct(&msg, 0, &mut budget, 1)?;
            Ok(RpcMessage::Release {
                id: rel.read_u32(&msg, 0),
                reference_count: rel.read_u32(&msg, 4),
            })
        }
        8 => {
            let boot = root.read_struct(&msg, 0, &mut budget, 1)?;
            Ok(RpcMessage::Bootstrap {
                question_id: boot.read_u32(&msg, 0),
            })
        }
        13 => Ok(RpcMessage::Disembargo),
        other => Ok(RpcMessage::Other(other)),
    }
}

/// Decodes `RegisterConnectionParams` from a framed `rpc::Message::call` payload.
pub fn decode_register_connection_params_from_call(
    bytes: &[u8],
) -> Result<RegisterConnectionParams, TunnelError> {
    let msg = WireMessage::parse(bytes)?;
    let mut budget = TraversalBudget::for_frame(bytes.len());
    let root = msg.root_struct(&mut budget)?;
    if root.read_u16(&msg, 0) != 2 {
        return Err(TunnelError::Capnp("expected rpc::Message::call".into()));
    }
    let call = root.read_struct(&msg, 0, &mut budget, 1)?;
    let payload = call.read_struct(&msg, 1, &mut budget, 2)?;
    let params = payload.read_struct(&msg, 0, &mut budget, 3)?;

    let conn_index = params.read_u8(&msg, 0);
    let auth_s = params.read_struct(&msg, 0, &mut budget, 4)?;
    let account_tag = auth_s.read_text(&msg, 0, &mut budget, 5)?;
    let tunnel_secret = auth_s.read_data(&msg, 1, &mut budget, 5)?;
    let tunnel_id = params.read_data(&msg, 1, &mut budget, 4)?;

    let opts_s = params.read_struct(&msg, 2, &mut budget, 4)?;
    let replace_existing = opts_s.read_bool(&msg, 0);
    let compression_quality = opts_s.read_u8(&msg, 1);
    let num_previous_attempts = opts_s.read_u8(&msg, 2);
    let origin_local_ip = opts_s.read_data(&msg, 1, &mut budget, 5)?;

    let client_s = opts_s.read_struct(&msg, 0, &mut budget, 5)?;
    let client_id = client_s.read_data(&msg, 0, &mut budget, 6)?;
    let features = client_s.read_text_list(&msg, 1, &mut budget, 6)?;
    let version = client_s.read_text(&msg, 2, &mut budget, 6)?;
    let arch = client_s.read_text(&msg, 3, &mut budget, 6)?;

    Ok(RegisterConnectionParams {
        auth: TunnelAuth {
            account_tag,
            tunnel_secret,
        },
        tunnel_id,
        conn_index,
        options: ConnectionOptions {
            client: ClientInfo {
                client_id,
                features,
                version,
                arch,
            },
            origin_local_ip,
            replace_existing,
            compression_quality,
            num_previous_attempts,
        },
    })
}

/// Decodes `ConnectionResponse` from a framed `rpc::Message::return` carrying
/// `RegisterConnectionResults`.
pub fn decode_register_connection_response_from_return(
    bytes: &[u8],
) -> Result<ConnectionResponse, TunnelError> {
    let msg = WireMessage::parse(bytes)?;
    let mut budget = TraversalBudget::for_frame(bytes.len());
    let root = msg.root_struct(&mut budget)?;
    if root.read_u16(&msg, 0) != 3 {
        return Err(TunnelError::Capnp("expected rpc::Message::return".into()));
    }
    let ret = root.read_struct(&msg, 0, &mut budget, 1)?;
    if ret.read_u16(&msg, 6) != 0 {
        return Err(TunnelError::Capnp("expected rpc::Return::results".into()));
    }
    let payload = ret.read_struct(&msg, 0, &mut budget, 2)?;
    let results = payload.read_struct(&msg, 0, &mut budget, 3)?;
    let conn_resp = results.read_struct(&msg, 0, &mut budget, 4)?;

    let union_tag = conn_resp.read_u16(&msg, 0);
    match union_tag {
        0 => {
            let err_s = conn_resp.read_struct(&msg, 0, &mut budget, 5)?;
            let retry_after_ns = err_s.read_i64(&msg, 0);
            let should_retry = err_s.read_bool(&msg, 64);
            let cause = err_s.read_text(&msg, 0, &mut budget, 6)?;
            Ok(ConnectionResponse::Error(ConnectionError {
                cause,
                retry_after_ns,
                should_retry,
            }))
        }
        1 => {
            let det_s = conn_resp.read_struct(&msg, 0, &mut budget, 5)?;
            let tunnel_is_remotely_managed = det_s.read_bool(&msg, 0);
            let uuid = det_s.read_data(&msg, 0, &mut budget, 6)?;
            let location_name = det_s.read_text(&msg, 1, &mut budget, 6)?;
            Ok(ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid,
                location_name,
                tunnel_is_remotely_managed,
            }))
        }
        other => Err(TunnelError::Capnp(format!(
            "unknown ConnectionResponse union tag {other}"
        ))),
    }
}

fn decode_exception(
    msg: &WireMessage<'_>,
    exc: StructRef,
    budget: &mut TraversalBudget,
    depth: usize,
) -> Result<RpcException, TunnelError> {
    let reason = exc.read_text(msg, 0, budget, depth)?;
    let error_type = exc.read_u16(msg, 4);
    Ok(RpcException { reason, error_type })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate_with_official_capnp(bytes: &[u8]) {
        let mut slice = bytes;
        let reader = capnp::serialize::read_message(
            &mut slice,
            capnp::message::ReaderOptions::new(),
        )
        .expect("official capnp::serialize::read_message must accept encoded frame");
        assert!(slice.is_empty(), "all frame bytes must be consumed");
        let _root = reader
            .get_root::<capnp::any_pointer::Reader<'_>>()
            .expect("valid root pointer");
    }

    #[test]
    fn test_connect_request_and_response_roundtrip_null_empty_error() {
        let req = ConnectRequest {
            dest: "http://demo.trycloudflare.com/ws?v=1".to_string(),
            connection_type: ConnectionType::Websocket,
            metadata: vec![
                (HTTP_METHOD_KEY.to_string(), "GET".to_string()),
                (HTTP_HOST_KEY.to_string(), "demo.trycloudflare.com".to_string()),
                ("HttpHeader:origin".to_string(), "https://demo.trycloudflare.com".to_string()),
            ],
        };
        let req_bytes = encode_connect_request(&req);
        validate_with_official_capnp(&req_bytes);
        let decoded_req = decode_connect_request(&req_bytes).unwrap();
        assert_eq!(decoded_req, req);

        // Empty error MUST leave ptr[0] strictly NULL (all-zero word) on the wire.
        let ok_resp = ConnectResponse {
            error: String::new(),
            metadata: vec![
                (HTTP_STATUS_KEY.to_string(), "200".to_string()),
                ("HttpHeader:content-type".to_string(), "text/html".to_string()),
            ],
        };
        let ok_bytes = encode_connect_response(&ok_resp);
        validate_with_official_capnp(&ok_bytes);
        // Header is 8B (words[0] = root pointer at bytes 8..16; root struct data=0, ptrs=2 starts at word 1 = bytes 16..32).
        // ptr[0] (error) is at word 1 -> bytes 16..24.
        let error_ptr_word = u64::from_le_bytes(ok_bytes[16..24].try_into().unwrap());
        assert_eq!(
            error_ptr_word, 0,
            "ConnectResponse.error must be NULL pointer (0) when empty"
        );
        let decoded_ok = decode_connect_response(&ok_bytes).unwrap();
        assert_eq!(decoded_ok, ok_resp);

        // Non-empty error sets ptr[0] to non-null Text pointer.
        let err_resp = ConnectResponse {
            error: "tcp tunneling not supported".to_string(),
            metadata: vec![(HTTP_STATUS_KEY.to_string(), "501".to_string())],
        };
        let err_bytes = encode_connect_response(&err_resp);
        validate_with_official_capnp(&err_bytes);
        let err_ptr_word = u64::from_le_bytes(err_bytes[16..24].try_into().unwrap());
        assert_ne!(err_ptr_word, 0);
        assert_eq!(decode_connect_response(&err_bytes).unwrap(), err_resp);
    }

    #[test]
    fn test_finish_release_result_caps_xor_mask() {
        // release_result_caps = false -> wire bit 32 MUST be 1 (default true XOR false = 1).
        let bytes_false = encode_finish(7, false);
        validate_with_official_capnp(&bytes_false);
        // Layout: 8B header, word 0 root ptr, word 1 Message data, word 2 Message ptr[0],
        // word 3 Finish data (bytes 32..40): u32 question_id at 32..36, bit 32 at byte 36 bit 0.
        assert_eq!(u32::from_le_bytes(bytes_false[32..36].try_into().unwrap()), 7);
        assert_eq!(
            bytes_false[36] & 1,
            1,
            "release_result_caps=false must encode wire bit 32 as 1"
        );
        assert_eq!(
            decode_rpc_message(&bytes_false).unwrap(),
            RpcMessage::Finish {
                question_id: 7,
                release_result_caps: false,
            }
        );

        // release_result_caps = true -> wire bit 32 MUST be 0 (default true XOR true = 0).
        let bytes_true = encode_finish(9, true);
        validate_with_official_capnp(&bytes_true);
        assert_eq!(u32::from_le_bytes(bytes_true[32..36].try_into().unwrap()), 9);
        assert_eq!(
            bytes_true[36] & 1,
            0,
            "release_result_caps=true must encode wire bit 32 as 0"
        );
        assert_eq!(
            decode_rpc_message(&bytes_true).unwrap(),
            RpcMessage::Finish {
                question_id: 9,
                release_result_caps: true,
            }
        );
    }

    #[test]
    fn test_register_connection_params_and_results_roundtrip() {
        let auth = TunnelAuth {
            account_tag: "acct-999".to_string(),
            tunnel_secret: vec![0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4],
        };
        let tunnel_id = [0x11u8; 16];
        let options = ConnectionOptions {
            client: ClientInfo {
                client_id: vec![0x22u8; 16],
                features: vec![
                    "allow_remote_config".to_string(),
                    "serialized_headers".to_string(),
                    "support_datagram_v2".to_string(),
                    "support_quic_eof".to_string(),
                    "management_logs".to_string(),
                ],
                version: "0.1.0".to_string(),
                arch: "linux/x86_64".to_string(),
            },
            origin_local_ip: vec![127, 0, 0, 1],
            replace_existing: true,
            compression_quality: 2,
            num_previous_attempts: 3,
        };

        let call_bytes =
            encode_register_connection_call(1, 0, &auth, &tunnel_id, 0, &options);
        validate_with_official_capnp(&call_bytes);

        let decoded_msg = decode_rpc_message(&call_bytes).unwrap();
        assert_eq!(
            decoded_msg,
            RpcMessage::Call(RpcCall {
                question_id: 1,
                target_imported_cap: Some(0),
                interface_id: REGISTRATION_SERVER_INTERFACE_ID,
                method_id: METHOD_REGISTER_CONNECTION,
                send_results_to: 0,
            })
        );

        let decoded_params = decode_register_connection_params_from_call(&call_bytes).unwrap();
        assert_eq!(decoded_params.auth, auth);
        assert_eq!(decoded_params.tunnel_id, tunnel_id);
        assert_eq!(decoded_params.conn_index, 0);
        assert_eq!(decoded_params.options, options);

        // ConnectionDetails return roundtrip
        let details_resp = ConnectionResponse::ConnectionDetails(ConnectionDetails {
            uuid: vec![0x33u8; 16],
            location_name: "SJC".to_string(),
            tunnel_is_remotely_managed: true,
        });
        let ret_details_bytes = encode_register_connection_return(1, &details_resp);
        validate_with_official_capnp(&ret_details_bytes);
        assert_eq!(
            decode_register_connection_response_from_return(&ret_details_bytes).unwrap(),
            details_resp
        );

        // ConnectionError return roundtrip (verifies i64 retryAfter@0 & bit@64 shouldRetry!)
        let err_resp = ConnectionResponse::Error(ConnectionError {
            cause: "EDUPCONN".to_string(),
            retry_after_ns: 5_000_000_000,
            should_retry: true,
        });
        let ret_err_bytes = encode_register_connection_return(1, &err_resp);
        validate_with_official_capnp(&ret_err_bytes);
        assert_eq!(
            decode_register_connection_response_from_return(&ret_err_bytes).unwrap(),
            err_resp
        );

        // Also validate Bootstrap, BootstrapReturn, UnregisterCall, Release with official capnp
        for frame in [
            encode_bootstrap(0),
            encode_bootstrap_return(0, 0),
            encode_unregister_connection_call(2, 0),
            encode_empty_return(2),
            encode_release(0, 1),
            encode_exception_return(1, "boom", 0),
            encode_abort("fatal", 2),
        ] {
            validate_with_official_capnp(&frame);
        }
    }

    #[test]
    fn test_multi_segment_far_pointer_decode() {
        // Build a 3-segment ConnectResponse message exercising BOTH:
        // - Single-far pointer: seg0 ConnectResponse.error (ptr[0]) -> seg1 landing pad -> seg1 text "err-far"
        // - Double-far pointer: seg0 ConnectResponse.metadata (ptr[1]) -> seg1 2-word landing pad -> seg2 composite list of 1 Metadata { key: "HttpStatus", val: "503" }

        // Segment 2: composite list of 1 Metadata (tag word + 2 ptr words + key text + val text)
        // Word 0: tag word (count=1, data=0, ptrs=2)
        // Word 1: elem0.ptr[0] -> key text at word 3 ("HttpStatus\0" = 11 bytes = 2 words -> words 3..5)
        // Word 2: elem0.ptr[1] -> val text at word 5 ("503\0" = 4 bytes = 1 word -> word 5)
        let mut seg2 = vec![0u64; 6];
        seg2[0] = (1u64 << 2) | (2u64 << 48); // composite tag: 1 elem, data=0, ptrs=2
        // ptr at word 1 pointing to word 3: offset = 3 - (1+1) = 1; byte list (C=2), len=11
        seg2[1] = 1u64 | (1u64 << 2) | (2u64 << 32) | (11u64 << 35);
        // ptr at word 2 pointing to word 5: offset = 5 - (2+1) = 2; byte list (C=2), len=4
        seg2[2] = 1u64 | (2u64 << 2) | (2u64 << 32) | (4u64 << 35);
        let key_bytes = b"HttpStatus\0";
        for (i, &b) in key_bytes.iter().enumerate() {
            seg2[3 + i / 8] |= (b as u64) << ((i % 8) * 8);
        }
        let val_bytes = b"503\0";
        for (i, &b) in val_bytes.iter().enumerate() {
            seg2[5] |= (b as u64) << (i * 8);
        }

        // Segment 1:
        // Word 0: single-far landing pad for error text -> points to word 1 ("err-far\0" = 8 bytes = 1 word)
        // Word 1: "err-far\0"
        // Word 2: double-far landing pad word 0 -> single-far pointer to (seg=2, offset=0)
        // Word 3: double-far landing pad word 1 -> composite list tag (offset=0, C=7, content_words=2)
        let mut seg1 = vec![0u64; 4];
        seg1[0] = 1u64 | (2u64 << 32) | (8u64 << 35); // offset 0 -> word 1
        let err_bytes = b"err-far\0";
        for (i, &b) in err_bytes.iter().enumerate() {
            seg1[1] |= (b as u64) << (i * 8);
        }
        seg1[2] = 2u64 | (2u64 << 32); // single-far to seg 2 word 0
        seg1[3] = 1u64 | (7u64 << 32) | (2u64 << 35); // composite list, offset 0, 2 content words

        // Segment 0:
        // Word 0: root struct pointer -> ConnectResponse at word 1 (data=0, ptrs=2)
        // Word 1: ptr[0] (error) -> single-far pointer to (seg=1, pad_offset=0)
        // Word 2: ptr[1] (metadata) -> double-far pointer to (seg=1, pad_offset=2)
        let mut seg0 = vec![0u64; 3];
        seg0[0] = 2u64 << 48; // struct at word 1, data=0, ptrs=2
        seg0[1] = 2u64 | (1u64 << 32); // single-far -> seg 1, word 0
        seg0[2] = 2u64 | (1u64 << 2) | (2u64 << 3) | (1u64 << 32); // double-far -> seg 1, word 2

        // Frame 3 segments: [seg_count-1=2][len0][len1][len2] (16 bytes, already 8B aligned!)
        let mut framed = Vec::new();
        framed.extend_from_slice(&2u32.to_le_bytes());
        framed.extend_from_slice(&(seg0.len() as u32).to_le_bytes());
        framed.extend_from_slice(&(seg1.len() as u32).to_le_bytes());
        framed.extend_from_slice(&(seg2.len() as u32).to_le_bytes());
        for seg in [&seg0, &seg1, &seg2] {
            for &w in seg {
                framed.extend_from_slice(&w.to_le_bytes());
            }
        }

        // Cross-check with official capnp library first!
        validate_with_official_capnp(&framed);

        let decoded = decode_connect_response(&framed).expect("multi-segment far pointer decode");
        assert_eq!(decoded.error, "err-far");
        assert_eq!(
            decoded.metadata,
            vec![("HttpStatus".to_string(), "503".to_string())]
        );
    }

    #[tokio::test]
    async fn test_framed_read_write_roundtrip_and_size_cap() {
        let msg = encode_bootstrap(42);
        let (mut client, mut server) = tokio::io::duplex(1024);
        write_framed_message(&mut client, &msg).await.unwrap();
        let read_back = read_framed_message(&mut server, 1024).await.unwrap();
        assert_eq!(read_back, msg);

        // Oversized message must be rejected before allocation.
        write_framed_message(&mut client, &msg).await.unwrap();
        let err = read_framed_message(&mut server, 8).await.unwrap_err();
        assert!(matches!(err, TunnelError::Capnp(_)));
    }

    #[test]
    fn test_zero_stride_composite_list_rejected_by_budget() {
        // Craft a 48-byte framed ConnectRequest whose metadata composite list declares
        // 67_000_000 zero-sized elements (data_words=0, ptr_words=0, content_words=0).
        // Per Cap'n Proto amplification-attack protection, every element must charge >= 1 word,
        // so this frame MUST fail TraversalBudget before any Vec::with_capacity allocation.
        let mut seg0 = vec![0u64; 5];
        // Word 0: root struct pointer -> word 1, data=1, ptrs=2
        seg0[0] = (1u64 << 32) | (2u64 << 48);
        // Word 1: data word (type = 0 Http)
        // Word 2: ptr[0] (dest = null)
        // Word 3: ptr[1] (metadata = composite list at offset 0 -> word 4, content_words = 0)
        seg0[3] = 1u64 | (7u64 << 32);
        // Word 4: composite tag word (elem_count = 67_000_000, data_words = 0, ptr_words = 0)
        seg0[4] = 67_000_000u64 << 2;

        let mut framed = Vec::new();
        framed.extend_from_slice(&0u32.to_le_bytes()); // 1 segment
        framed.extend_from_slice(&(seg0.len() as u32).to_le_bytes());
        for w in seg0 {
            framed.extend_from_slice(&w.to_le_bytes());
        }

        let err = decode_connect_request(&framed)
            .expect_err("zero-stride composite list amplification frame must be rejected");
        assert!(
            matches!(err, TunnelError::Capnp(ref msg) if msg.contains("budget")),
            "expected traversal budget rejection, got {err:?}"
        );
    }
}
