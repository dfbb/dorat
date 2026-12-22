//! Cloudflare Edge node discovery via RFC 1035 DNS SRV over DoT (`1.1.1.1:853`)
//! with automatic system DNS fallback (`region1/2.v2.argotunnel.com:7844`).

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;

use crate::error::TunnelError;

/// Canonical Cloudflare Tunnel v2 edge SRV record name.
pub const EDGE_SRV_NAME: &str = "_v2-origintunneld._tcp.argotunnel.com";
/// Cloudflare DoT resolver address (`1.1.1.1:853`).
pub const DOT_SERVER_ADDR: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 853);
/// TLS SNI for Cloudflare DoT.
pub const DOT_SNI: &str = "cloudflare-dns.com";
/// Timeout for DoT SRV query (connect + TLS + read).
pub const DOT_TIMEOUT: Duration = Duration::from_secs(8);
/// Public DoT resolvers rotated across DNS readiness polls to avoid single-resolver
/// negative-cache pinning when `*.trycloudflare.com` records take a moment to propagate.
pub const PUBLIC_DOT_RESOLVERS: &[(SocketAddr, &str)] = &[
    (
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 853),
        "cloudflare-dns.com",
    ),
    (
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 0, 0, 1)), 853),
        "cloudflare-dns.com",
    ),
    (
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 853),
        "dns.google",
    ),
    (
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4)), 853),
        "dns.google",
    ),
];
/// Per-attempt timeout for public hostname DNS readiness probes.
pub const PUBLIC_DNS_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
/// Fallback regional edge CNAMEs used if DoT `1.1.1.1:853` is unreachable.
pub const FALLBACK_EDGE_TARGETS: &[(&str, u16)] = &[
    ("region1.v2.argotunnel.com", 7844),
    ("region2.v2.argotunnel.com", 7844),
];

const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const DNS_RCODE_NXDOMAIN: u16 = 3;
const MAX_DNS_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_DNS_NAME_JUMPS: usize = 16;
const MAX_DNS_NAME_LEN: usize = 255;

/// Parsed RFC 2782 DNS SRV answer record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrvRecord {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: String,
}

/// Encodes an RFC 1035 DNS query packet for the given `qtype` (`QCLASS=IN`, `RD=1`).
fn encode_dns_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12 + name.len() + 6);
    // Header: ID, Flags (RD=1 -> 0x0100), QDCOUNT=1, AN/NS/AR=0
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());

    // QNAME
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        buf.push(len as u8);
        buf.extend_from_slice(&bytes[..len]);
    }
    buf.push(0); // Root label terminator

    // QTYPE, QCLASS = IN (1)
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    buf
}

/// Encodes an RFC 1035 DNS query packet asking for `SRV` (`QTYPE=33`, `QCLASS=1`, `RD=1`).
pub fn encode_srv_query(id: u16, name: &str) -> Vec<u8> {
    encode_dns_query(id, name, DNS_TYPE_SRV)
}

/// Encodes an RFC 1035 DNS query packet asking for `A` (`QTYPE=1`, `QCLASS=1`, `RD=1`).
pub fn encode_a_query(id: u16, name: &str) -> Vec<u8> {
    encode_dns_query(id, name, DNS_TYPE_A)
}

/// Decodes an RFC 1035 DNS response packet containing `A` / `AAAA` address answers.
///
/// Returns `Ok(Vec::new())` on `NXDOMAIN` (`RCODE=3`) or `NOERROR` with zero address records
/// so callers can distinguish clean negative answers from transport/protocol failures.
pub fn decode_ip_response(packet: &[u8], expected_id: u16) -> Result<Vec<IpAddr>, TunnelError> {
    if packet.len() < 12 {
        return Err(TunnelError::Discovery(
            "DNS response shorter than 12-byte header".to_string(),
        ));
    }

    let id = u16::from_be_bytes([packet[0], packet[1]]);
    if id != expected_id {
        return Err(TunnelError::Discovery(format!(
            "DNS response ID mismatch: expected 0x{expected_id:04x}, got 0x{id:04x}"
        )));
    }

    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if (flags & 0x8000) == 0 {
        return Err(TunnelError::Discovery(
            "DNS packet is not a response (QR=0)".to_string(),
        ));
    }
    let rcode = flags & 0x000f;
    if rcode == DNS_RCODE_NXDOMAIN {
        return Ok(Vec::new());
    }
    if rcode != 0 {
        return Err(TunnelError::Discovery(format!(
            "DNS server returned error RCODE {rcode}"
        )));
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qdcount {
        let _ = decode_dns_name(packet, &mut offset)?;
        if offset + 4 > packet.len() {
            return Err(TunnelError::Discovery(
                "truncated DNS question section".to_string(),
            ));
        }
        offset += 4;
    }

    let mut addrs = Vec::new();
    for _ in 0..ancount {
        let _ = decode_dns_name(packet, &mut offset)?;
        if offset + 10 > packet.len() {
            return Err(TunnelError::Discovery(
                "truncated DNS answer header".to_string(),
            ));
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let rdlength = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
        offset += 10;

        let rdata_end = offset
            .checked_add(rdlength)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| {
                TunnelError::Discovery("DNS answer RDATA extends past end of packet".to_string())
            })?;

        if rclass == DNS_CLASS_IN {
            if rtype == DNS_TYPE_A && rdlength == 4 {
                addrs.push(IpAddr::V4(Ipv4Addr::new(
                    packet[offset],
                    packet[offset + 1],
                    packet[offset + 2],
                    packet[offset + 3],
                )));
            } else if rtype == DNS_TYPE_AAAA && rdlength == 16 {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&packet[offset..offset + 16]);
                addrs.push(IpAddr::V6(Ipv6Addr::from(octets)));
            }
        }

        offset = rdata_end;
    }

    Ok(addrs)
}

/// Decodes an RFC 1035 DNS response packet, validating the transaction ID,
/// resolving compression pointers with a loop-guard jump limit, and sorting
/// returned SRV records by `(priority ASC, weight DESC, target ASC)`.
pub fn decode_srv_response(packet: &[u8], expected_id: u16) -> Result<Vec<SrvRecord>, TunnelError> {
    if packet.len() < 12 {
        return Err(TunnelError::Discovery(
            "DNS response shorter than 12-byte header".to_string(),
        ));
    }

    let id = u16::from_be_bytes([packet[0], packet[1]]);
    if id != expected_id {
        return Err(TunnelError::Discovery(format!(
            "DNS response ID mismatch: expected 0x{expected_id:04x}, got 0x{id:04x}"
        )));
    }

    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if (flags & 0x8000) == 0 {
        return Err(TunnelError::Discovery(
            "DNS packet is not a response (QR=0)".to_string(),
        ));
    }
    let rcode = flags & 0x000f;
    if rcode != 0 {
        return Err(TunnelError::Discovery(format!(
            "DNS server returned error RCODE {rcode}"
        )));
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qdcount {
        let _ = decode_dns_name(packet, &mut offset)?;
        if offset + 4 > packet.len() {
            return Err(TunnelError::Discovery(
                "truncated DNS question section".to_string(),
            ));
        }
        offset += 4; // QTYPE + QCLASS
    }

    let mut records = Vec::new();
    for _ in 0..ancount {
        let _ = decode_dns_name(packet, &mut offset)?;
        if offset + 10 > packet.len() {
            return Err(TunnelError::Discovery(
                "truncated DNS answer header".to_string(),
            ));
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        // TTL at offset + 4..offset + 8
        let rdlength = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
        offset += 10;

        let rdata_end = offset
            .checked_add(rdlength)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| {
                TunnelError::Discovery("DNS answer RDATA extends past end of packet".to_string())
            })?;

        if rtype == DNS_TYPE_SRV && rclass == DNS_CLASS_IN {
            if rdlength < 7 {
                return Err(TunnelError::Discovery(
                    "SRV RDATA shorter than 7 bytes".to_string(),
                ));
            }
            let priority = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
            let weight = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
            let port = u16::from_be_bytes([packet[offset + 4], packet[offset + 5]]);
            let mut target_cursor = offset + 6;
            let target = decode_dns_name(packet, &mut target_cursor)?;
            if target_cursor > rdata_end {
                return Err(TunnelError::Discovery(
                    "SRV target extends past RDATA boundary".to_string(),
                ));
            }
            if port > 0 && !target.is_empty() {
                records.push(SrvRecord {
                    priority,
                    weight,
                    port,
                    target,
                });
            }
        }

        offset = rdata_end;
    }

    records.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| b.weight.cmp(&a.weight))
            .then_with(|| a.target.cmp(&b.target))
    });

    Ok(records)
}

fn decode_dns_name(packet: &[u8], cursor: &mut usize) -> Result<String, TunnelError> {
    let mut labels: Vec<String> = Vec::new();
    let mut pos = *cursor;
    let mut jumped = false;
    let mut jumps = 0usize;
    let mut total_len = 0usize;

    loop {
        if pos >= packet.len() {
            return Err(TunnelError::Discovery(
                "truncated DNS domain name".to_string(),
            ));
        }
        let len_byte = packet[pos];
        match len_byte & 0xC0 {
            0x00 => {
                if len_byte == 0 {
                    if !jumped {
                        *cursor = pos + 1;
                    }
                    break;
                }
                let label_len = len_byte as usize;
                let start = pos + 1;
                let end = start + label_len;
                if end > packet.len() {
                    return Err(TunnelError::Discovery(
                        "DNS label extends past end of packet".to_string(),
                    ));
                }
                total_len += label_len + 1;
                if total_len > MAX_DNS_NAME_LEN {
                    return Err(TunnelError::Discovery(
                        "DNS name exceeds 255 bytes".to_string(),
                    ));
                }
                let label = std::str::from_utf8(&packet[start..end]).map_err(|_| {
                    TunnelError::Discovery("non-UTF-8 label in DNS response".to_string())
                })?;
                labels.push(label.to_ascii_lowercase());
                pos = end;
            }
            0xC0 => {
                if pos + 1 >= packet.len() {
                    return Err(TunnelError::Discovery(
                        "truncated DNS compression pointer".to_string(),
                    ));
                }
                jumps += 1;
                if jumps > MAX_DNS_NAME_JUMPS {
                    return Err(TunnelError::Discovery(
                        "DNS name compression pointer loop detected".to_string(),
                    ));
                }
                let ptr = (((len_byte & 0x3F) as usize) << 8) | (packet[pos + 1] as usize);
                if ptr >= packet.len() {
                    return Err(TunnelError::Discovery(
                        "DNS compression pointer out of bounds".to_string(),
                    ));
                }
                if !jumped {
                    *cursor = pos + 2;
                    jumped = true;
                }
                pos = ptr;
            }
            _ => {
                return Err(TunnelError::Discovery(format!(
                    "invalid DNS label length prefix 0x{len_byte:02x}"
                )));
            }
        }
    }

    Ok(labels.join("."))
}

/// Interleaves resolved edge `SocketAddr`s across regions, prioritizing all IPv4
/// addresses ahead of IPv6 addresses while preserving round-robin region diversity.
pub fn interleave_region_addrs(regions: Vec<Vec<SocketAddr>>) -> Vec<SocketAddr> {
    let mut v4_buckets: Vec<Vec<SocketAddr>> = Vec::with_capacity(regions.len());
    let mut v6_buckets: Vec<Vec<SocketAddr>> = Vec::with_capacity(regions.len());

    for region in regions {
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        for addr in region {
            if addr.is_ipv4() {
                v4.push(addr);
            } else {
                v6.push(addr);
            }
        }
        if !v4.is_empty() {
            v4_buckets.push(v4);
        }
        if !v6.is_empty() {
            v6_buckets.push(v6);
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for buckets in [&v4_buckets, &v6_buckets] {
        let max_len = buckets.iter().map(Vec::len).max().unwrap_or(0);
        for idx in 0..max_len {
            for bucket in buckets {
                if let Some(&addr) = bucket.get(idx)
                    && seen.insert(addr)
                {
                    out.push(addr);
                }
            }
        }
    }

    out
}

/// Discovers Cloudflare Edge QUIC addresses using DoT SRV (`1.1.1.1:853`) first,
/// falling back to system DNS lookup of `region1/2.v2.argotunnel.com:7844`.
pub async fn discover_edge_addrs() -> Result<Vec<SocketAddr>, TunnelError> {
    let targets: Vec<(String, u16)> = match query_dot_srv(EDGE_SRV_NAME).await {
        Ok(records) if !records.is_empty() => {
            tracing::debug!(count = records.len(), "discovered Cloudflare edge SRV targets via DoT");
            records.into_iter().map(|r| (r.target, r.port)).collect()
        }
        Ok(_) => {
            tracing::debug!("DoT SRV returned no records; falling back to system DNS");
            FALLBACK_EDGE_TARGETS
                .iter()
                .map(|&(h, p)| (h.to_string(), p))
                .collect()
        }
        Err(err) => {
            tracing::debug!(error = %err, "DoT SRV failed; falling back to system DNS");
            FALLBACK_EDGE_TARGETS
                .iter()
                .map(|&(h, p)| (h.to_string(), p))
                .collect()
        }
    };

    let mut resolved = resolve_targets(&targets).await;
    if resolved.is_empty() {
        let fallback: Vec<(String, u16)> = FALLBACK_EDGE_TARGETS
            .iter()
            .map(|&(h, p)| (h.to_string(), p))
            .collect();
        if fallback != targets {
            resolved = resolve_targets(&fallback).await;
        }
    }

    if resolved.is_empty() {
        return Err(TunnelError::Discovery(
            "no Cloudflare edge addresses resolved via DoT SRV or system DNS".to_string(),
        ));
    }

    Ok(resolved)
}

async fn resolve_targets(targets: &[(String, u16)]) -> Vec<SocketAddr> {
    let mut per_region = Vec::with_capacity(targets.len());
    for (host, port) in targets {
        match tokio::time::timeout(DOT_TIMEOUT, lookup_host((host.as_str(), *port))).await {
            Ok(Ok(addrs)) => {
                let list: Vec<SocketAddr> = addrs.collect();
                if !list.is_empty() {
                    per_region.push(list);
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(host = %host, port = *port, error = %err, "edge target lookup failed");
            }
            Err(_) => {
                tracing::debug!(host = %host, port = *port, "edge target lookup timed out");
            }
        }
    }
    interleave_region_addrs(per_region)
}

/// Probes whether `hostname` resolves to at least one `A`/`AAAA` record using rotating public
/// DoT resolvers (`1.1.1.1`, `1.0.0.1`, `8.8.8.8`, `8.8.4.4`).
///
/// Clean `NXDOMAIN`/`NODATA` responses return `Ok(Vec::new())` without touching system DNS (so
/// local OS negative caches are never poisoned). Only transport-level DoT failures fall back to
/// `tokio::net::lookup_host`.
pub async fn probe_public_hostname_dns(
    hostname: &str,
    attempt: usize,
) -> Result<Vec<IpAddr>, TunnelError> {
    let (resolver_addr, sni) = PUBLIC_DOT_RESOLVERS[attempt % PUBLIC_DOT_RESOLVERS.len()];
    match query_dot_ip(resolver_addr, sni, hostname, DNS_TYPE_A).await {
        Ok(ips) if !ips.is_empty() => Ok(ips),
        Ok(_) => {
            // DoT reached the resolver and got NXDOMAIN/NODATA for A; check AAAA on the same
            // resolver in case an IPv6-only record was published.
            match query_dot_ip(resolver_addr, sni, hostname, DNS_TYPE_AAAA).await {
                Ok(v6) => Ok(v6),
                Err(_) => Ok(Vec::new()),
            }
        }
        Err(dot_err) => {
            tracing::debug!(
                host = %hostname,
                resolver = %resolver_addr,
                error = %dot_err,
                "DoT public hostname probe failed; falling back to system DNS"
            );
            match tokio::time::timeout(PUBLIC_DNS_PROBE_TIMEOUT, lookup_host((hostname, 443))).await
            {
                Ok(Ok(addrs)) => Ok(addrs.map(|a| a.ip()).collect()),
                Ok(Err(_)) => Ok(Vec::new()),
                Err(_) => Err(dot_err),
            }
        }
    }
}

async fn query_dot_ip(
    resolver_addr: SocketAddr,
    sni: &str,
    hostname: &str,
    qtype: u16,
) -> Result<Vec<IpAddr>, TunnelError> {
    let mut id_bytes = [0u8; 2];
    getrandom::fill(&mut id_bytes)
        .map_err(|e| TunnelError::Discovery(format!("failed to generate DNS query ID: {e}")))?;
    let query_id = u16::from_be_bytes(id_bytes);
    let query = encode_dns_query(query_id, hostname, qtype);
    let resp = send_dot_query(resolver_addr, sni, &query, PUBLIC_DNS_PROBE_TIMEOUT).await?;
    decode_ip_response(&resp, query_id)
}

async fn query_dot_srv(srv_name: &str) -> Result<Vec<SrvRecord>, TunnelError> {
    let mut id_bytes = [0u8; 2];
    getrandom::fill(&mut id_bytes)
        .map_err(|e| TunnelError::Discovery(format!("failed to generate DNS query ID: {e}")))?;
    let query_id = u16::from_be_bytes(id_bytes);
    let query = encode_srv_query(query_id, srv_name);
    let resp = send_dot_query(DOT_SERVER_ADDR, DOT_SNI, &query, DOT_TIMEOUT).await?;
    decode_srv_response(&resp, query_id)
}

async fn send_dot_query(
    server_addr: SocketAddr,
    sni: &str,
    query: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, TunnelError> {
    tokio::time::timeout(timeout, send_dot_query_inner(server_addr, sni, query))
        .await
        .map_err(|_| TunnelError::Discovery(format!("DoT query to {server_addr} timed out")))?
}

async fn send_dot_query_inner(
    server_addr: SocketAddr,
    sni: &str,
    query: &[u8],
) -> Result<Vec<u8>, TunnelError> {
    crate::quic::ensure_crypto_provider();

    let query_len = u16::try_from(query.len())
        .map_err(|_| TunnelError::Discovery("DNS query exceeds u16::MAX".to_string()))?;

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_config =
        rustls::ClientConfig::builder_with_provider(crate::quic::ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| TunnelError::TlsConfig(format!("invalid TLS protocol versions: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_config));

    let tcp = TcpStream::connect(server_addr)
        .await
        .map_err(|e| TunnelError::Discovery(format!("DoT TCP connect failed: {e}")))?;
    let _ = tcp.set_nodelay(true);

    let server_name = ServerName::try_from(sni.to_string())
        .map_err(|e| TunnelError::TlsConfig(format!("invalid DoT SNI: {e}")))?;
    let mut tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| TunnelError::Discovery(format!("DoT TLS handshake failed: {e}")))?;

    // RFC 7858 TCP/DoT 2-byte big-endian length prefix.
    let mut frame = Vec::with_capacity(2 + query.len());
    frame.extend_from_slice(&query_len.to_be_bytes());
    frame.extend_from_slice(query);
    tls.write_all(&frame)
        .await
        .map_err(|e| TunnelError::Discovery(format!("DoT write failed: {e}")))?;
    tls.flush()
        .await
        .map_err(|e| TunnelError::Discovery(format!("DoT flush failed: {e}")))?;

    let mut len_buf = [0u8; 2];
    tls.read_exact(&mut len_buf)
        .await
        .map_err(|e| TunnelError::Discovery(format!("DoT read length failed: {e}")))?;
    let resp_len = u16::from_be_bytes(len_buf) as usize;
    if resp_len == 0 || resp_len > MAX_DNS_RESPONSE_BYTES {
        return Err(TunnelError::Discovery(format!(
            "invalid DoT response length {resp_len}"
        )));
    }

    let mut resp = vec![0u8; resp_len];
    tls.read_exact(&mut resp)
        .await
        .map_err(|e| TunnelError::Discovery(format!("DoT read body failed: {e}")))?;

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    fn encode_label(out: &mut Vec<u8>, label: &str) {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }

    #[test]
    fn test_srv_query_encode_and_decode_with_compression_pointers() {
        let query_id = 0x42A1;
        let query = encode_srv_query(query_id, EDGE_SRV_NAME);
        assert_eq!(&query[0..2], &query_id.to_be_bytes());
        assert_eq!(&query[2..4], &0x0100u16.to_be_bytes()); // RD=1
        assert_eq!(&query[4..6], &1u16.to_be_bytes()); // QDCOUNT=1
        assert_eq!(&query[query.len() - 4..query.len() - 2], &33u16.to_be_bytes());
        assert_eq!(&query[query.len() - 2..], &1u16.to_be_bytes());

        // Construct a realistic RFC 1035 response with 3 SRV answers using compression pointers.
        let mut resp = Vec::new();
        resp.extend_from_slice(&query_id.to_be_bytes());
        resp.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, NOERROR
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        resp.extend_from_slice(&3u16.to_be_bytes()); // ANCOUNT=3
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());

        // Question at offset 12: _v2-origintunneld._tcp.argotunnel.com
        let qname_offset = resp.len();
        assert_eq!(qname_offset, 12);
        encode_label(&mut resp, "_v2-origintunneld");
        encode_label(&mut resp, "_tcp");
        let argotunnel_offset = resp.len();
        encode_label(&mut resp, "argotunnel");
        encode_label(&mut resp, "com");
        resp.push(0);
        resp.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Helper to push an SRV RR whose owner name points to qname_offset and target
        // uses a compression pointer to `argotunnel.com` at argotunnel_offset.
        let push_srv = |buf: &mut Vec<u8>, priority: u16, weight: u16, port: u16, prefix: &[&str]| {
            buf.extend_from_slice(&((0xC000u16) | (qname_offset as u16)).to_be_bytes());
            buf.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
            buf.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
            buf.extend_from_slice(&300u32.to_be_bytes()); // TTL

            let mut rdata = Vec::new();
            rdata.extend_from_slice(&priority.to_be_bytes());
            rdata.extend_from_slice(&weight.to_be_bytes());
            rdata.extend_from_slice(&port.to_be_bytes());
            for label in prefix {
                encode_label(&mut rdata, label);
            }
            rdata.extend_from_slice(&((0xC000u16) | (argotunnel_offset as u16)).to_be_bytes());

            buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            buf.extend_from_slice(&rdata);
        };

        // Intentionally out of priority/weight order to verify sorting.
        push_srv(&mut resp, 20, 10, 7844, &["backup", "v2"]);
        push_srv(&mut resp, 10, 5, 7844, &["region2", "v2"]);
        push_srv(&mut resp, 10, 10, 7844, &["region1", "v2"]);

        let records = decode_srv_response(&resp, query_id).expect("valid SRV decode");
        assert_eq!(records.len(), 3);
        assert_eq!(
            records[0],
            SrvRecord {
                priority: 10,
                weight: 10,
                port: 7844,
                target: "region1.v2.argotunnel.com".to_string(),
            }
        );
        assert_eq!(
            records[1],
            SrvRecord {
                priority: 10,
                weight: 5,
                port: 7844,
                target: "region2.v2.argotunnel.com".to_string(),
            }
        );
        assert_eq!(
            records[2],
            SrvRecord {
                priority: 20,
                weight: 10,
                port: 7844,
                target: "backup.v2.argotunnel.com".to_string(),
            }
        );
    }

    #[test]
    fn test_srv_decode_rejects_pointer_loop_and_mismatched_id() {
        // Mismatched ID
        let mut pkt = vec![0u8; 12];
        pkt[0..2].copy_from_slice(&0x1111u16.to_be_bytes());
        pkt[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        assert!(matches!(
            decode_srv_response(&pkt, 0x2222),
            Err(TunnelError::Discovery(msg)) if msg.contains("ID mismatch")
        ));

        // Self-referential compression pointer loop at offset 12 -> 0xC00C
        let mut loop_pkt = Vec::new();
        loop_pkt.extend_from_slice(&0x3333u16.to_be_bytes());
        loop_pkt.extend_from_slice(&0x8180u16.to_be_bytes());
        loop_pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        loop_pkt.extend_from_slice(&0u16.to_be_bytes());
        loop_pkt.extend_from_slice(&0u16.to_be_bytes());
        loop_pkt.extend_from_slice(&0u16.to_be_bytes());
        loop_pkt.extend_from_slice(&0xC00Cu16.to_be_bytes()); // pointer to self (offset 12)
        loop_pkt.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        loop_pkt.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        assert!(matches!(
            decode_srv_response(&loop_pkt, 0x3333),
            Err(TunnelError::Discovery(msg)) if msg.contains("loop")
        ));
    }

    #[test]
    fn test_interleave_region_addrs_prioritizes_ipv4_across_regions() {
        let r1_v4_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 41, 192, 1)), 7844);
        let r1_v4_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 41, 192, 2)), 7844);
        let r1_v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 7844);
        let r2_v4_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 41, 200, 1)), 7844);
        let r2_v6 = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 1)),
            7844,
        );

        let result = interleave_region_addrs(vec![
            vec![r1_v6, r1_v4_a, r1_v4_b],
            vec![r2_v6, r2_v4_a, r1_v4_a], // duplicate r1_v4_a should be deduped
        ]);

        assert_eq!(result, vec![r1_v4_a, r2_v4_a, r1_v4_b, r1_v6, r2_v6]);
    }

    #[test]
    fn test_a_query_encode_and_decode_valid_and_nxdomain() {
        let query_id = 0x77BB;
        let query = encode_a_query(query_id, "demo.trycloudflare.com");
        assert_eq!(&query[0..2], &query_id.to_be_bytes());
        assert_eq!(&query[query.len() - 4..query.len() - 2], &1u16.to_be_bytes());
        assert_eq!(&query[query.len() - 2..], &1u16.to_be_bytes());

        // Valid response with 1 A record and 1 AAAA record
        let mut resp = Vec::new();
        resp.extend_from_slice(&query_id.to_be_bytes());
        resp.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, NOERROR
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        resp.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        encode_label(&mut resp, "demo");
        encode_label(&mut resp, "trycloudflare");
        encode_label(&mut resp, "com");
        resp.push(0);
        resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: A 104.16.231.132
        resp.extend_from_slice(&0xC00Cu16.to_be_bytes());
        resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        resp.extend_from_slice(&300u32.to_be_bytes());
        resp.extend_from_slice(&4u16.to_be_bytes());
        resp.extend_from_slice(&[104, 16, 231, 132]);

        // Answer 2: AAAA 2606:4700::1
        resp.extend_from_slice(&0xC00Cu16.to_be_bytes());
        resp.extend_from_slice(&DNS_TYPE_AAAA.to_be_bytes());
        resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        resp.extend_from_slice(&300u32.to_be_bytes());
        resp.extend_from_slice(&16u16.to_be_bytes());
        resp.extend_from_slice(&Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 1).octets());

        let ips = decode_ip_response(&resp, query_id).expect("valid A/AAAA decode");
        assert_eq!(
            ips,
            vec![
                IpAddr::V4(Ipv4Addr::new(104, 16, 231, 132)),
                IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 1)),
            ]
        );

        // NXDOMAIN (RCODE=3) returns empty Vec cleanly rather than an error
        let mut nx = vec![0u8; 12];
        nx[0..2].copy_from_slice(&query_id.to_be_bytes());
        nx[2..4].copy_from_slice(&0x8183u16.to_be_bytes()); // QR=1, RCODE=3 (NXDOMAIN)
        let nx_ips = decode_ip_response(&nx, query_id).expect("NXDOMAIN decodes to empty");
        assert!(nx_ips.is_empty());
    }
}
