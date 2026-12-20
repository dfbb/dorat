//! Provider-specific SSH control-stream URL extraction and strict allowlist validation.

use dorat_core::protocol::TunnelProvider;

/// Extracts and validates the assigned public tunnel hostname (lowercase, no port) from a
/// single line emitted by the given SSH provider's control channel.
pub fn parse_provider_url(provider: TunnelProvider, line: &str) -> Option<String> {
    match provider {
        TunnelProvider::TunnlGg => {
            parse_tunnl_gg_line(line, &[".tunnl.gg"], &[])
        }
        TunnelProvider::LocalhostRun => {
            parse_localhost_run_line(line, &[".lhr.life", ".localhost.run"], &["admin.localhost.run"])
        }
        TunnelProvider::TunlOnline => {
            parse_tunl_online_line(line, &[".tunl.online"], &[])
        }
        TunnelProvider::Cloudflare => None,
    }
}

/// Extracts and validates a public hostname using an explicit allowlist/denylist (used by
/// `RusshTunnelProvider` with its configured profile).
pub(crate) fn parse_provider_url_with_rules(
    provider: TunnelProvider,
    line: &str,
    allowed_suffixes: &[&str],
    denied_hosts: &[&str],
) -> Option<String> {
    match provider {
        TunnelProvider::TunnlGg => parse_tunnl_gg_line(line, allowed_suffixes, denied_hosts),
        TunnelProvider::LocalhostRun => {
            parse_localhost_run_line(line, allowed_suffixes, denied_hosts)
        }
        TunnelProvider::TunlOnline => parse_tunl_online_line(line, allowed_suffixes, denied_hosts),
        TunnelProvider::Cloudflare => None,
    }
}

fn parse_tunnl_gg_line(
    line: &str,
    allowed_suffixes: &[&str],
    denied_hosts: &[&str],
) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    if val.get("event").and_then(|v| v.as_str()) != Some("tunnel") {
        return None;
    }
    let url = val.get("url").and_then(|v| v.as_str())?;
    validate_ssh_public_url(url, allowed_suffixes, denied_hosts)
}

fn parse_localhost_run_line(
    line: &str,
    allowed_suffixes: &[&str],
    denied_hosts: &[&str],
) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    if val.get("type").and_then(|v| v.as_str()) != Some("run.localhost.tunnel.registered") {
        return None;
    }
    let addr = val
        .get("data")
        .and_then(|d| d.get("address"))
        .and_then(|v| v.as_str())?;
    let candidate = format!("https://{addr}");
    validate_ssh_public_url(&candidate, allowed_suffixes, denied_hosts)
}

fn parse_tunl_online_line(
    line: &str,
    allowed_suffixes: &[&str],
    denied_hosts: &[&str],
) -> Option<String> {
    let bytes = line.as_bytes();
    let mut idx = 0usize;
    while idx + 8 <= bytes.len() {
        if bytes[idx..idx + 8].eq_ignore_ascii_case(b"https://") {
            let mut end = idx + 8;
            while end < bytes.len() && is_url_scan_byte(bytes[end]) {
                end += 1;
            }
            if let Some(token) = line.get(idx..end)
                && let Some(host) = validate_ssh_public_url(token, allowed_suffixes, denied_hosts)
            {
                return Some(host);
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    None
}

fn is_url_scan_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'.' | b':' | b'/' | b'_' | b'?' | b'#' | b'@' | b'%' | b'-'
        )
}

/// Validates a candidate public HTTPS URL against the provider's strict subdomain allowlist.
///
/// Enforces:
/// - `https://` scheme (case-insensitive)
/// - At most one trailing `/`
/// - No userinfo (`@`), path (`/`), query (`?`), fragment (`#`), whitespace, or control bytes
/// - Port omitted or explicitly `:443`
/// - Valid lowercase ASCII DNS hostname strictly under `allowed_suffixes` and not in `denied_hosts`
pub(crate) fn validate_ssh_public_url(
    raw: &str,
    allowed_suffixes: &[&str],
    denied_hosts: &[&str],
) -> Option<String> {
    let head = raw.as_bytes().get(..8)?;
    if !head.eq_ignore_ascii_case(b"https://") {
        return None;
    }
    let rest = &raw[8..];
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() {
        return None;
    }

    if rest.bytes().any(|b| {
        !b.is_ascii()
            || b.is_ascii_whitespace()
            || b.is_ascii_control()
            || matches!(b, b'/' | b'@' | b'?' | b'#')
    }) {
        return None;
    }

    let host_raw = match rest.split_once(':') {
        Some((h, port_str)) => {
            if port_str != "443" {
                return None;
            }
            h
        }
        None => rest,
    };

    if host_raw.is_empty() || host_raw.len() > 253 {
        return None;
    }

    for label in host_raw.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
    }

    let host = host_raw.to_ascii_lowercase();
    if denied_hosts
        .iter()
        .any(|denied| host.eq_ignore_ascii_case(denied))
    {
        return None;
    }

    for suffix in allowed_suffixes {
        let suffix_lower = suffix.to_ascii_lowercase();
        if let Some(prefix) = host.strip_suffix(&suffix_lower)
            && !prefix.is_empty()
        {
            return Some(host);
        }
    }

    None
}
