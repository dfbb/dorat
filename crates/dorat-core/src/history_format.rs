use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};
use serde::{Deserialize, Serialize};

use crate::history_crypto::{
    HISTORY_AEAD_OVERHEAD, HistoryCipher, HistoryCryptoError, crypto_err_to_io,
};

/// 4-byte magic prefix for `screen.ckpt.zlib` files.
pub const DCKP_MAGIC: [u8; 4] = *b"DCKP";
/// 4-byte magic prefix for `screen.wal` frame headers.
pub const DWAL_MAGIC: [u8; 4] = *b"DWAL";
/// Binary format version for both `DCKP` checkpoints and `DWAL` frames.
pub const HISTORY_FORMAT_VERSION: u8 = 1;
/// Bit flag in `DCKP` `bytes[5]` and `DWAL` `hdr[6]` indicating AES-256-GCM encrypted payload.
pub const HISTORY_FLAG_ENCRYPTED_AES_256_GCM: u8 = 0x01;
/// Exact header size in bytes for `screen.ckpt.zlib` (`4+1+1+2+2+4+8+4+4 = 30`).
pub const DCKP_HEADER_LEN: usize = 30;
/// Exact frame header size in bytes for `screen.wal` (`4+1+1+2+8+4+4 = 24`).
pub const DWAL_HEADER_LEN: usize = 24;
/// Maximum allowed payload size in bytes for a single WAL frame (4 MiB).
pub const MAX_WAL_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum allowed compressed payload size for a checkpoint file (64 MiB).
pub const MAX_CHECKPOINT_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Safety upper bound when decompressing history payloads to guard against zip bombs.
pub const MAX_DECOMPRESSED_HISTORY_BYTES: usize = 128 * 1024 * 1024;

/// Generates a random RFC 4122 UUIDv4 string using `getrandom` (lowercase hyphenated).
pub fn generate_tab_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        let lo = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ pid.rotate_left(17);
        let hi = lo.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ seq.rotate_right(13);
        bytes[0..8].copy_from_slice(&lo.to_le_bytes());
        bytes[8..16].copy_from_slice(&hi.to_le_bytes());
    }
    // RFC 4122 version 4 and variant 1 (10xx).
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

/// Validates that a tab ID is strictly safe to use as a single path component under `history_dir`:
/// non-empty, `<= 128` bytes, and containing ONLY ASCII alphanumerics and `'-'`.
/// Rejects `.`, `..`, `/`, `\`, NUL, spaces, and any path traversal characters.
pub fn is_safe_tab_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Decoded header metadata for a `screen.ckpt.zlib` primary-screen checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointHeader {
    pub cols: u16,
    pub rows: u16,
    pub max_lines: u32,
    pub last_seq: u64,
}

fn ieee_crc32_parts(prefix: &[u8], payload: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(prefix);
    crc.update(payload);
    crc.sum()
}

fn zlib_compress(input: &[u8], level: Compression) -> io::Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), level);
    enc.write_all(input)?;
    enc.finish()
}

fn zlib_decompress_bounded(input: &[u8], max_out: usize) -> io::Result<Vec<u8>> {
    let decoder = ZlibDecoder::new(input);
    let mut limited = decoder.take((max_out as u64).saturating_add(1));
    let mut out = Vec::new();
    limited.read_to_end(&mut out)?;
    if out.len() > max_out {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("decompressed history payload exceeds {max_out} bytes"),
        ));
    }
    Ok(out)
}

/// Returns `true` if `bytes` begins with a `DCKP` header carrying `HISTORY_FLAG_ENCRYPTED_AES_256_GCM`.
pub fn is_checkpoint_bytes_encrypted(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && bytes[0..4] == DCKP_MAGIC
        && (bytes[5] & HISTORY_FLAG_ENCRYPTED_AES_256_GCM) != 0
}

/// Encodes a primary-screen VT replay payload into a plaintext `DCKP` binary checkpoint
/// (30-byte header + zlib level-6 payload + IEEE CRC32).
///
/// Always encodes with `flags = 0x00` (unencrypted), e.g. for in-memory closed-tab restore.
pub fn encode_checkpoint(header: &CheckpointHeader, raw_replay: &[u8]) -> io::Result<Vec<u8>> {
    encode_checkpoint_with_cipher(header, raw_replay, None)
}

/// Encodes a primary-screen VT replay payload into a `DCKP` binary checkpoint, optionally
/// encrypting the zlib-compressed payload with AES-256-GCM (`flags = 0x01`, AAD = `&bytes[0..26]`).
pub fn encode_checkpoint_with_cipher(
    header: &CheckpointHeader,
    raw_replay: &[u8],
    cipher: Option<&HistoryCipher>,
) -> io::Result<Vec<u8>> {
    let compressed = zlib_compress(raw_replay, Compression::new(6))?;
    let (flags, wire_payload_len) = if cipher.is_some() {
        let len = compressed
            .len()
            .checked_add(HISTORY_AEAD_OVERHEAD)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "encrypted checkpoint payload length overflow",
                )
            })?;
        (HISTORY_FLAG_ENCRYPTED_AES_256_GCM, len)
    } else {
        (0u8, compressed.len())
    };

    if wire_payload_len > MAX_CHECKPOINT_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "compressed checkpoint payload {wire_payload_len} exceeds max {MAX_CHECKPOINT_PAYLOAD_BYTES}"
            ),
        ));
    }
    let payload_len = u32::try_from(wire_payload_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "checkpoint payload length overflows u32",
        )
    })?;

    let mut out = Vec::with_capacity(DCKP_HEADER_LEN + wire_payload_len);
    out.extend_from_slice(&DCKP_MAGIC);
    out.push(HISTORY_FORMAT_VERSION);
    out.push(flags);
    out.extend_from_slice(&header.cols.to_le_bytes());
    out.extend_from_slice(&header.rows.to_le_bytes());
    out.extend_from_slice(&header.max_lines.to_le_bytes());
    out.extend_from_slice(&header.last_seq.to_le_bytes());
    out.extend_from_slice(&payload_len.to_le_bytes());
    debug_assert_eq!(out.len(), DCKP_HEADER_LEN - 4);

    let payload = if let Some(c) = cipher {
        let encrypted = c.encrypt_with_aad(&out[0..26], &compressed).map_err(crypto_err_to_io)?;
        debug_assert_eq!(encrypted.len(), wire_payload_len);
        encrypted
    } else {
        compressed
    };

    let crc = ieee_crc32_parts(&out[0..26], &payload);
    out.extend_from_slice(&crc.to_le_bytes());
    debug_assert_eq!(out.len(), DCKP_HEADER_LEN);
    out.extend_from_slice(&payload);
    Ok(out)
}

fn parse_and_validate_checkpoint_envelope(bytes: &[u8]) -> io::Result<(CheckpointHeader, bool)> {
    if bytes.len() < DCKP_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "truncated checkpoint header: got {} bytes, expected at least {}",
                bytes.len(),
                DCKP_HEADER_LEN
            ),
        ));
    }
    if bytes[0..4] != DCKP_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid checkpoint magic",
        ));
    }
    if bytes[4] != HISTORY_FORMAT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported checkpoint version: {}", bytes[4]),
        ));
    }
    let encrypted = match bytes[5] {
        0 => false,
        HISTORY_FLAG_ENCRYPTED_AES_256_GCM => true,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported checkpoint flags: {other}"),
            ));
        }
    };

    let cols = u16::from_le_bytes([bytes[6], bytes[7]]);
    let rows = u16::from_le_bytes([bytes[8], bytes[9]]);
    let max_lines = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    let last_seq = u64::from_le_bytes([
        bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21],
    ]);
    let payload_len = u32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]) as usize;
    let stored_crc = u32::from_le_bytes([bytes[26], bytes[27], bytes[28], bytes[29]]);

    if payload_len > MAX_CHECKPOINT_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("checkpoint payload length {payload_len} exceeds limit"),
        ));
    }
    if encrypted && payload_len < HISTORY_AEAD_OVERHEAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "encrypted checkpoint payload length {payload_len} shorter than AEAD overhead {HISTORY_AEAD_OVERHEAD}"
            ),
        ));
    }
    let expected_total = DCKP_HEADER_LEN
        .checked_add(payload_len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "checkpoint length overflow"))?;
    if bytes.len() != expected_total {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "checkpoint length mismatch: expected {expected_total} bytes, got {}",
                bytes.len()
            ),
        ));
    }

    let payload = &bytes[DCKP_HEADER_LEN..];
    let computed_crc = ieee_crc32_parts(&bytes[0..26], payload);
    if computed_crc != stored_crc {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "checkpoint CRC32 mismatch: expected 0x{stored_crc:08x}, got 0x{computed_crc:08x}"
            ),
        ));
    }

    Ok((
        CheckpointHeader {
            cols,
            rows,
            max_lines,
            last_seq,
        },
        encrypted,
    ))
}

/// Decodes and validates a plaintext `DCKP` binary checkpoint (header, exact length, CRC32, zlib payload).
pub fn decode_checkpoint(bytes: &[u8]) -> io::Result<(CheckpointHeader, Vec<u8>)> {
    decode_checkpoint_with_cipher(bytes, None)
}

/// Decodes and validates a `DCKP` binary checkpoint, transparently decrypting `flags = 0x01`
/// payloads with `cipher` (using `&bytes[0..26]` as AAD).
pub fn decode_checkpoint_with_cipher(
    bytes: &[u8],
    cipher: Option<&HistoryCipher>,
) -> io::Result<(CheckpointHeader, Vec<u8>)> {
    let (header, encrypted) = parse_and_validate_checkpoint_envelope(bytes)?;
    let payload = &bytes[DCKP_HEADER_LEN..];

    let raw_replay = if encrypted {
        let Some(c) = cipher else {
            return Err(crypto_err_to_io(HistoryCryptoError::MissingKey));
        };
        let compressed = c
            .decrypt_with_aad(&bytes[0..26], payload)
            .map_err(crypto_err_to_io)?;
        zlib_decompress_bounded(&compressed, MAX_DECOMPRESSED_HISTORY_BYTES)?
    } else {
        zlib_decompress_bounded(payload, MAX_DECOMPRESSED_HISTORY_BYTES)?
    };

    Ok((header, raw_replay))
}

/// Atomically encodes and writes a plaintext checkpoint file to `path` via temp file + `sync_all` + `rename`.
pub fn write_checkpoint_atomic(
    path: &Path,
    header: &CheckpointHeader,
    raw_replay: &[u8],
) -> io::Result<()> {
    write_checkpoint_atomic_with_cipher(path, header, raw_replay, None)
}

/// Atomically encodes and writes a checkpoint file to `path`, optionally encrypted with `cipher`.
pub fn write_checkpoint_atomic_with_cipher(
    path: &Path,
    header: &CheckpointHeader,
    raw_replay: &[u8],
    cipher: Option<&HistoryCipher>,
) -> io::Result<()> {
    let encoded = encode_checkpoint_with_cipher(header, raw_replay, cipher)?;
    atomic_write_bytes(path, &encoded)
}

/// Validates a checkpoint file's header, flags (`0x00` or `0x01`), length, and CRC32
/// without decrypting or decompressing its payload.
pub fn validate_checkpoint_file(path: &Path) -> io::Result<CheckpointHeader> {
    let bytes = fs::read(path)?;
    let (header, _) = parse_and_validate_checkpoint_envelope(&bytes)?;
    Ok(header)
}

/// Reads and decodes a plaintext checkpoint file from `path`.
pub fn read_checkpoint_file(path: &Path) -> io::Result<(CheckpointHeader, Vec<u8>)> {
    read_checkpoint_file_with_cipher(path, None)
}

/// Reads and decodes a checkpoint file from `path`, decrypting with `cipher` when encrypted.
pub fn read_checkpoint_file_with_cipher(
    path: &Path,
    cipher: Option<&HistoryCipher>,
) -> io::Result<(CheckpointHeader, Vec<u8>)> {
    let bytes = fs::read(path)?;
    decode_checkpoint_with_cipher(&bytes, cipher)
}

/// Discriminant for frames in `screen.wal`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalFrameKind {
    PtyOutputZlib = 1,
    Resize = 2,
}

impl TryFrom<u8> for WalFrameKind {
    type Error = io::Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::PtyOutputZlib),
            2 => Ok(Self::Resize),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown WAL frame kind: {other}"),
            )),
        }
    }
}

/// A single decoded WAL frame from `screen.wal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalFrame {
    pub seq: u64,
    pub kind: WalFrameKind,
    pub payload: Vec<u8>,
}

/// Encodes a `WalFrame` into its plaintext 24-byte `DWAL` header + payload bytes.
pub fn encode_wal_frame(frame: &WalFrame) -> io::Result<Vec<u8>> {
    encode_wal_frame_with_cipher(frame, None)
}

/// Encodes a `WalFrame` into its 24-byte `DWAL` header + payload bytes, optionally
/// encrypting the payload with AES-256-GCM (`hdr[6] = 0x01`, `hdr[7] = 0x00`, AAD = `&hdr[0..20]`).
pub fn encode_wal_frame_with_cipher(
    frame: &WalFrame,
    cipher: Option<&HistoryCipher>,
) -> io::Result<Vec<u8>> {
    let (flags, wire_payload_len) = if cipher.is_some() {
        let len = frame
            .payload
            .len()
            .checked_add(HISTORY_AEAD_OVERHEAD)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "encrypted WAL frame payload length overflow",
                )
            })?;
        (HISTORY_FLAG_ENCRYPTED_AES_256_GCM, len)
    } else {
        (0u8, frame.payload.len())
    };

    if wire_payload_len > MAX_WAL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "WAL frame payload {wire_payload_len} exceeds MAX_WAL_FRAME_BYTES ({MAX_WAL_FRAME_BYTES})"
            ),
        ));
    }
    let payload_len = u32::try_from(wire_payload_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAL frame payload length overflows u32",
        )
    })?;

    let mut out = Vec::with_capacity(DWAL_HEADER_LEN + wire_payload_len);
    out.extend_from_slice(&DWAL_MAGIC);
    out.push(HISTORY_FORMAT_VERSION);
    out.push(frame.kind as u8);
    out.push(flags); // hdr[6] = flags
    out.push(0u8); // hdr[7] = reserved (must remain 0)
    out.extend_from_slice(&frame.seq.to_le_bytes());
    out.extend_from_slice(&payload_len.to_le_bytes());
    debug_assert_eq!(out.len(), DWAL_HEADER_LEN - 4);

    if let Some(c) = cipher {
        let encrypted = c
            .encrypt_with_aad(&out[0..20], &frame.payload)
            .map_err(crypto_err_to_io)?;
        debug_assert_eq!(encrypted.len(), wire_payload_len);
        let crc = ieee_crc32_parts(&out[0..20], &encrypted);
        out.extend_from_slice(&crc.to_le_bytes());
        debug_assert_eq!(out.len(), DWAL_HEADER_LEN);
        out.extend_from_slice(&encrypted);
    } else {
        let crc = ieee_crc32_parts(&out[0..20], &frame.payload);
        out.extend_from_slice(&crc.to_le_bytes());
        debug_assert_eq!(out.len(), DWAL_HEADER_LEN);
        out.extend_from_slice(&frame.payload);
    }

    Ok(out)
}

/// Compresses `raw_pty` with zlib level 1 and encodes a plaintext `WalFrameKind::PtyOutputZlib` frame.
pub fn encode_pty_output_wal_frame(seq: u64, raw_pty: &[u8]) -> io::Result<Vec<u8>> {
    encode_pty_output_wal_frame_with_cipher(seq, raw_pty, None)
}

/// Compresses `raw_pty` with zlib level 1 and encodes a `WalFrameKind::PtyOutputZlib` frame,
/// optionally encrypted with `cipher`.
pub fn encode_pty_output_wal_frame_with_cipher(
    seq: u64,
    raw_pty: &[u8],
    cipher: Option<&HistoryCipher>,
) -> io::Result<Vec<u8>> {
    let compressed = zlib_compress(raw_pty, Compression::fast())?;
    encode_wal_frame_with_cipher(
        &WalFrame {
            seq,
            kind: WalFrameKind::PtyOutputZlib,
            payload: compressed,
        },
        cipher,
    )
}

/// Decompresses the zlib payload of a `WalFrameKind::PtyOutputZlib` frame.
pub fn decode_pty_output_wal_payload(payload: &[u8]) -> io::Result<Vec<u8>> {
    zlib_decompress_bounded(payload, MAX_DECOMPRESSED_HISTORY_BYTES)
}

/// Encodes a plaintext `WalFrameKind::Resize` frame with `(cols, rows)` LE payload.
pub fn encode_resize_wal_frame(seq: u64, cols: u16, rows: u16) -> io::Result<Vec<u8>> {
    encode_resize_wal_frame_with_cipher(seq, cols, rows, None)
}

/// Encodes a `WalFrameKind::Resize` frame with `(cols, rows)` LE payload, optionally encrypted.
pub fn encode_resize_wal_frame_with_cipher(
    seq: u64,
    cols: u16,
    rows: u16,
    cipher: Option<&HistoryCipher>,
) -> io::Result<Vec<u8>> {
    let mut payload = Vec::with_capacity(4);
    payload.extend_from_slice(&cols.to_le_bytes());
    payload.extend_from_slice(&rows.to_le_bytes());
    encode_wal_frame_with_cipher(
        &WalFrame {
            seq,
            kind: WalFrameKind::Resize,
            payload,
        },
        cipher,
    )
}

/// Decodes the 4-byte `(cols, rows)` LE payload of a `WalFrameKind::Resize` frame.
pub fn decode_resize_wal_payload(payload: &[u8]) -> io::Result<(u16, u16)> {
    if payload.len() != 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid resize WAL payload length: {}", payload.len()),
        ));
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    Ok((cols, rows))
}

/// Result of an O(header + CRC32) structural scan of `screen.wal` (zero decryption / zero KeyStore).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalStructuralScan {
    pub max_seq: u64,
    pub frame_count: usize,
    pub has_encrypted_frames: bool,
    pub repaired: bool,
}

struct ParsedWalSlice<'a> {
    hdr: &'a [u8],
    seq: u64,
    kind: WalFrameKind,
    encrypted: bool,
    payload: &'a [u8],
    frame_len: usize,
}

fn parse_next_wal_slice(data: &[u8], offset: usize) -> Option<ParsedWalSlice<'_>> {
    let remaining = data.len() - offset;
    if remaining < DWAL_HEADER_LEN {
        return None;
    }
    let hdr = &data[offset..offset + DWAL_HEADER_LEN];
    if hdr[0..4] != DWAL_MAGIC || hdr[4] != HISTORY_FORMAT_VERSION {
        return None;
    }
    let kind = WalFrameKind::try_from(hdr[5]).ok()?;
    let encrypted = match hdr[6] {
        0 => false,
        HISTORY_FLAG_ENCRYPTED_AES_256_GCM => true,
        _ => return None,
    };
    if hdr[7] != 0 {
        return None;
    }
    let seq = u64::from_le_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);
    let payload_len = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]) as usize;
    let stored_crc = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);

    if payload_len > MAX_WAL_FRAME_BYTES {
        return None;
    }
    if encrypted && payload_len < HISTORY_AEAD_OVERHEAD {
        return None;
    }
    let frame_len = DWAL_HEADER_LEN.checked_add(payload_len)?;
    if remaining < frame_len {
        return None;
    }

    let payload = &data[offset + DWAL_HEADER_LEN..offset + frame_len];
    let computed_crc = ieee_crc32_parts(&hdr[0..20], payload);
    if computed_crc != stored_crc {
        return None;
    }

    Some(ParsedWalSlice {
        hdr,
        seq,
        kind,
        encrypted,
        payload,
        frame_len,
    })
}

/// Structurally scans `screen.wal` (header, flags, bounds, CRC32) without decrypting any
/// encrypted frame or touching any key store, truncating trailing structural corruption in-place.
pub fn scan_wal_frames_and_repair_structural(path: &Path) -> io::Result<WalStructuralScan> {
    let data = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(WalStructuralScan::default()),
        Err(e) => return Err(e),
    };

    let mut max_seq = 0u64;
    let mut frame_count = 0usize;
    let mut has_encrypted_frames = false;
    let mut offset = 0usize;
    let mut repaired = false;

    while offset < data.len() {
        let Some(frame) = parse_next_wal_slice(&data, offset) else {
            repaired = true;
            break;
        };
        max_seq = max_seq.max(frame.seq);
        frame_count += 1;
        has_encrypted_frames |= frame.encrypted;
        offset += frame.frame_len;
    }

    if repaired {
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(offset as u64)?;
        file.sync_all()?;
    }

    Ok(WalStructuralScan {
        max_seq,
        frame_count,
        has_encrypted_frames,
        repaired,
    })
}

/// Sequentially reads and validates all plaintext frames in `screen.wal`.
pub fn read_wal_frames_and_repair(path: &Path) -> io::Result<(Vec<WalFrame>, bool)> {
    read_wal_frames_and_repair_with_cipher(path, None)
}

/// Sequentially reads and validates all frames in `screen.wal`, supporting mixed plaintext
/// (`hdr[6] == 0x00`) and AES-256-GCM encrypted (`hdr[6] == 0x01`) frames.
///
/// - If `path` does not exist, returns `Ok((Vec::new(), false))`.
/// - On structural corruption (bad magic/version/kind/flags/reserved, length > 4 MiB, truncated
///   frame, or CRC32 mismatch), truncates the file in-place at `last_good_offset` and returns
///   `(valid_frames, true)`.
/// - On a structurally valid (valid CRC32) encrypted frame whose key is missing (`MissingKey`)
///   or whose AEAD authentication fails (`AuthenticationFailed`), returns an `io::Error` wrapping
///   `HistoryCryptoError` **without** truncating or modifying `path`.
pub fn read_wal_frames_and_repair_with_cipher(
    path: &Path,
    cipher: Option<&HistoryCipher>,
) -> io::Result<(Vec<WalFrame>, bool)> {
    let data = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        Err(e) => return Err(e),
    };

    let mut frames = Vec::new();
    let mut offset = 0usize;
    let mut repaired = false;

    while offset < data.len() {
        let Some(slice) = parse_next_wal_slice(&data, offset) else {
            repaired = true;
            break;
        };

        let payload = if slice.encrypted {
            let Some(c) = cipher else {
                return Err(crypto_err_to_io(HistoryCryptoError::MissingKey));
            };
            c.decrypt_with_aad(&slice.hdr[0..20], slice.payload)
                .map_err(crypto_err_to_io)?
        } else {
            slice.payload.to_vec()
        };

        frames.push(WalFrame {
            seq: slice.seq,
            kind: slice.kind,
            payload,
        });
        offset += slice.frame_len;
    }

    if repaired {
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(offset as u64)?;
        file.sync_all()?;
    }

    Ok((frames, repaired))
}

/// Atomically re-encrypts any plaintext `screen.ckpt.zlib` and `screen.wal` files in `tab_dir`
/// using `cipher`, skipping files that are already encrypted and never touching `shell_history`.
///
/// Returns `Ok(true)` if at least one file was rewritten, or `Ok(false)` if everything was
/// already encrypted or absent.
pub fn reencrypt_tab_history_files(tab_dir: &Path, cipher: &HistoryCipher) -> io::Result<bool> {
    let mut rewritten = false;

    let ckpt_path = tab_dir.join("screen.ckpt.zlib");
    match fs::read(&ckpt_path) {
        Ok(bytes) => {
            if !is_checkpoint_bytes_encrypted(&bytes) {
                let (header, raw_replay) = decode_checkpoint_with_cipher(&bytes, None)?;
                write_checkpoint_atomic_with_cipher(&ckpt_path, &header, &raw_replay, Some(cipher))?;
                rewritten = true;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let wal_path = tab_dir.join("screen.wal");
    match fs::read(&wal_path) {
        Ok(data) if !data.is_empty() => {
            let mut offset = 0usize;
            let mut has_plaintext_frame = false;
            while offset < data.len() {
                let Some(slice) = parse_next_wal_slice(&data, offset) else {
                    break;
                };
                if !slice.encrypted {
                    has_plaintext_frame = true;
                    break;
                }
                offset += slice.frame_len;
            }

            if has_plaintext_frame {
                let (frames, _) = read_wal_frames_and_repair_with_cipher(&wal_path, Some(cipher))?;
                let mut encoded_wal = Vec::new();
                for frame in &frames {
                    let encoded = encode_wal_frame_with_cipher(frame, Some(cipher))?;
                    encoded_wal.extend_from_slice(&encoded);
                }
                atomic_write_bytes(&wal_path, &encoded_wal)?;
                rewritten = true;
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    Ok(rewritten)
}

/// Checks whether `entry` starts with a zsh extended history header `: <timestamp>:<elapsed>;`
/// and returns the raw command payload slice after `;`.
fn zsh_extended_command_slice(entry: &[u8]) -> Option<&[u8]> {
    let rest = entry.strip_prefix(b": ")?;
    let mut i = 0;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i >= rest.len() || rest[i] != b':' {
        return None;
    }
    i += 1;
    let dur_start = i;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == dur_start || i >= rest.len() || rest[i] != b';' {
        return None;
    }
    Some(&rest[i + 1..])
}

fn is_illegal_history_byte(b: u8) -> bool {
    (b < 0x20 && !matches!(b, b'\t' | b'\r' | b'\n')) || b == 0x7f
}

fn is_ascii_blank(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| b.is_ascii_whitespace())
}

fn strip_trailing_cr(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

/// Compacts a per-tab `shell_history` file in place atomically using raw bytes:
/// - Missing file is a no-op (`Ok(())`).
/// - Strips ONLY NUL (`0x00`), illegal C0 control bytes (preserving `\t`, `\r`, `\n`), and DEL (`0x7F`);
///   preserves ALL high bytes (`>= 0x80`, including Zsh metafied UTF-8/CJK bytes) verbatim.
/// - Preserves zsh extended history (`: timestamp:0;cmd`) multi-line continuation entries intact.
/// - Deduplicates consecutive identical commands (comparing command bodies for zsh extended entries,
///   keeping the newer entry).
/// - Caps to the newest `max_entries` entries and skips rewriting when output equals input.
pub fn compact_shell_history(path: &Path, max_entries: usize) -> io::Result<()> {
    let raw = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };

    if max_entries == 0 {
        if raw.is_empty() {
            return Ok(());
        }
        return atomic_write_bytes(path, b"");
    }

    let cleaned: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|&b| !is_illegal_history_byte(b))
        .collect();

    let body = cleaned.strip_suffix(b"\n").unwrap_or(&cleaned);
    let lines: Vec<&[u8]> = body.split(|&b| b == b'\n').collect();
    let mut entries: Vec<Vec<u8>> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if is_ascii_blank(line) {
            i += 1;
            continue;
        }

        if zsh_extended_command_slice(line).is_some() {
            let mut entry = line.to_vec();
            let mut prev_ended_with_backslash = strip_trailing_cr(line).ends_with(b"\\");
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                if !prev_ended_with_backslash && zsh_extended_command_slice(next).is_some() {
                    break;
                }
                if !prev_ended_with_backslash && is_ascii_blank(next) {
                    i += 1;
                    continue;
                }
                entry.push(b'\n');
                entry.extend_from_slice(next);
                prev_ended_with_backslash = strip_trailing_cr(next).ends_with(b"\\");
                i += 1;
            }
            let cmd_body = zsh_extended_command_slice(&entry).unwrap_or(&entry);
            if !is_ascii_blank(cmd_body) {
                entries.push(entry);
            }
        } else {
            entries.push(line.to_vec());
            i += 1;
        }
    }

    // Consecutive deduplication (keep latest timestamp on duplicate zsh commands).
    let mut deduped: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    for entry in entries {
        let key = strip_trailing_cr(zsh_extended_command_slice(&entry).unwrap_or(&entry));
        if let Some(last) = deduped.last_mut() {
            let last_key = strip_trailing_cr(zsh_extended_command_slice(last).unwrap_or(last));
            if last_key == key {
                *last = entry;
                continue;
            }
        }
        deduped.push(entry);
    }

    let start = deduped.len().saturating_sub(max_entries);
    let kept = &deduped[start..];

    let total_len: usize = kept.iter().map(|e| e.len() + 1).sum();
    let mut out = Vec::with_capacity(total_len);
    for entry in kept {
        out.extend_from_slice(entry);
        out.push(b'\n');
    }

    if out == raw {
        return Ok(());
    }

    atomic_write_bytes(path, &out)
}

/// Persisted desktop window geometry stored in `<history_dir>/window.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub screen_hint: Option<String>,
}

impl WindowGeometry {
    /// Returns `true` if all coordinates are finite and width/height are strictly positive.
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// Loads `window.json` if present. Returns `Ok(None)` when missing, or `Err(InvalidData)` on
/// corrupt JSON or non-finite/non-positive dimensions.
pub fn load_window_geometry(path: &Path) -> io::Result<Option<WindowGeometry>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let geom: WindowGeometry = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if !geom.is_valid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "window geometry contains non-finite or non-positive dimensions",
        ));
    }
    Ok(Some(geom))
}

/// Atomically writes `window.json` via unique sibling temp file + `sync_all` + `rename`.
pub fn save_window_geometry(path: &Path, geom: &WindowGeometry) -> io::Result<()> {
    if !geom.is_valid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "window geometry contains non-finite or non-positive dimensions",
        ));
    }
    let bytes = serde_json::to_vec_pretty(geom)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    atomic_write_bytes(path, &bytes)
}

/// Atomically writes `bytes` to `path` via a unique same-directory temporary file,
/// `sync_all()`, and `fs::rename`.
pub(crate) fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dorat-file");

    let pid = std::process::id();
    let mut created: Option<(PathBuf, fs::File)> = None;
    for attempt in 0u32..32 {
        let mut rnd = [0u8; 8];
        if getrandom::fill(&mut rnd).is_err() {
            rnd = (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes();
        }
        let suffix = u64::from_le_bytes(rnd);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{suffix:016x}"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp_path) {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    let (tmp_path, mut file) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create unique temporary file",
        )
    })?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    Ok(())
}
