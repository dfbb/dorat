//! Compile-time pre-gzipped embedded Web assets (`web/*`) and hardened
//! `DORAT_WEB_DIR` hot-reload with strict path-traversal protection.

use std::fs;
use std::path::Path;

include!(concat!(env!("OUT_DIR"), "/web_assets_table.rs"));

/// Environment variable enabling disk hot-reload of `web/*` assets during development.
pub const DORAT_WEB_DIR_ENV: &str = "DORAT_WEB_DIR";

/// Resolved static Web asset payload ready for HTTP transmission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetResponse {
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub is_gzip: bool,
}

/// Serves a Web asset for URL `path`.
///
/// - When `DORAT_WEB_DIR` is set to a non-empty directory path, reads fresh files
///   from disk with strict traversal & symlink-escape checks (`is_gzip = false`).
/// - Otherwise serves compile-time embedded bytes (returning pre-compressed gzip
///   bytes when `accept_gzip` is `true`, or raw uncompressed bytes when `false`).
pub fn serve_web_asset(path: &str, accept_gzip: bool) -> Option<AssetResponse> {
    if let Some(dir) = std::env::var_os(DORAT_WEB_DIR_ENV)
        && !dir.is_empty()
    {
        return serve_web_asset_from_dir(Path::new(&dir), path);
    }
    serve_embedded_asset(path, accept_gzip)
}

/// Serves a compile-time embedded Web asset without consulting `DORAT_WEB_DIR`.
pub fn serve_embedded_asset(path: &str, accept_gzip: bool) -> Option<AssetResponse> {
    let normalized = normalize_and_validate_asset_path(path)?;
    let asset = EMBEDDED_ASSETS
        .binary_search_by_key(&normalized.as_str(), |entry| entry.path)
        .ok()
        .map(|idx| &EMBEDDED_ASSETS[idx])?;

    let (body, is_gzip) = if accept_gzip {
        (asset.gz.to_vec(), true)
    } else {
        (asset.raw.to_vec(), false)
    };
    Some(AssetResponse {
        content_type: asset.content_type,
        body,
        is_gzip,
    })
}

/// Serves a Web asset from `web_dir` on disk with strict canonical path-traversal guards.
///
/// Rejects any path containing `..`, `\`, NUL bytes, control characters, malformed percent
/// escapes, hidden dotfiles, drive prefixes, symlinks escaping `web_dir`, or non-regular files.
pub fn serve_web_asset_from_dir(web_dir: &Path, path: &str) -> Option<AssetResponse> {
    let normalized = normalize_and_validate_asset_path(path)?;
    let canon_web_dir = fs::canonicalize(web_dir).ok()?;
    if !canon_web_dir.is_dir() {
        return None;
    }

    let mut candidate = canon_web_dir.clone();
    for segment in normalized.trim_start_matches('/').split('/') {
        if segment.is_empty() {
            return None;
        }
        candidate.push(segment);
    }

    let canon_file = fs::canonicalize(&candidate).ok()?;
    if !canon_file.starts_with(&canon_web_dir) {
        return None;
    }
    let meta = fs::metadata(&canon_file).ok()?;
    if !meta.is_file() {
        return None;
    }

    let body = fs::read(&canon_file).ok()?;
    Some(AssetResponse {
        content_type: content_type_for_path(&normalized),
        body,
        is_gzip: false,
    })
}

/// Returns the MIME `Content-Type` header value for a normalized asset URL path.
pub fn content_type_for_path(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Strictly validates and normalizes a static asset URL path before lookup or disk join.
fn normalize_and_validate_asset_path(raw_path: &str) -> Option<String> {
    let path_only = raw_path.split(['?', '#']).next().unwrap_or("");
    if contains_forbidden_raw_chars(path_only) {
        return None;
    }

    let decoded = percent_decode_strict(path_only)?;
    if contains_forbidden_raw_chars(&decoded) {
        return None;
    }

    if decoded.is_empty() || decoded == "/" {
        return Some("/index.html".to_string());
    }

    let rel = decoded.strip_prefix('/')?;
    if rel.is_empty() {
        return Some("/index.html".to_string());
    }

    let mut segments = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.contains(':')
        {
            return None;
        }
        segments.push(seg);
    }

    // Never serve test or bootstrap source files even when DORAT_WEB_DIR points at the repo's web/ folder.
    if matches!(segments.first().copied(), Some("test" | "bootstrap")) {
        return None;
    }

    Some(format!("/{}", segments.join("/")))
}

fn contains_forbidden_raw_chars(s: &str) -> bool {
    s.contains("..")
        || s.contains('\\')
        || s.bytes()
            .any(|b| b == 0 || b < 0x20 || b == 0x7f)
}

fn percent_decode_strict(input: &str) -> Option<String> {
    if !input.contains('%') {
        return Some(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex_digit(bytes[i + 1])?;
            let lo = from_hex_digit(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
