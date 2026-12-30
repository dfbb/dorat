use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dorat_core::config::{
    Config, ConfigPatch, ConfigWriteError, ensure_remote_password_populated, load_config_lenient,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, DEFAULT_REMOTE_PORT, MAX_FRAME_LEN, MAX_TUNNEL_LOG_ENTRIES,
    MAX_WIRE_BATCH_FRAMES, PROTOCOL_VERSION, ProtocolError, RemoteTunnelState, ResizeReason,
    ServerControl, SnapshotPhase, TAG_COMPRESSED_DEFLATE, TAG_FRAME_BATCH, TabGridSize,
    TunnelLogEntry, TunnelLogLevel, TunnelProvider, TunnelStage, WIRE_COMPRESS_THRESHOLD_BYTES,
    WireFrame, decode_frame, decode_wire_packet, encode_frame, encode_wire_packet, read_ipc_frame,
    write_ipc_frame,
};
use dorat_core::ring::{RingOverflow, SeqEventRing, SeqPayload};
use dorat_core::security::{
    AuthGuard, AuthResult, MAX_SESSIONS, MIN_REMOTE_PASSWORD_LEN, REMOTE_PASSWORD_GENERATED_LEN,
    SESSION_COOKIE_NAME, SESSION_TTL, SecurityError, TrustedProxy, extract_session_cookie,
    format_clear_session_cookie, format_remote_url_with_token, format_session_cookie,
    generate_remote_password, is_loopback_host, normalize_remote_host,
    parse_remote_host_with_token, strip_url_fragment, validate_password_strength,
    validate_remote_bind_addr,
};
use dorat_core::workspace::{TabAgentStatus, TabExitState, TabMeta, Workspace};
use ipnet::IpNet;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn test_wire_frame_exact_binary_layout_and_seq_ring_overflow() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(MAX_FRAME_LEN, 16 * 1024 * 1024);
    assert_eq!(DEFAULT_REMOTE_PORT, 31577);

    // 1. Tag 0x01: ControlJson -> [0x01][utf8_json_bytes...]
    let f1 = WireFrame::ControlJson(r#"{"type":"ping","nonce":7}"#.to_string());
    let b1 = encode_frame(&f1);
    assert_eq!(b1[0], 0x01);
    assert_eq!(&b1[1..], br#"{"type":"ping","nonce":7}"#);
    assert_eq!(decode_frame(&b1).unwrap(), f1);

    // 2. Tag 0x02: PtyInput -> [0x02][tab_id: u16 LE + utf8][raw_bytes...]
    let f2 = WireFrame::PtyInput {
        tab_id: "t1".to_string(),
        data: Bytes::from_static(b"ls\r"),
    };
    let b2 = encode_frame(&f2);
    let mut expected_b2 = vec![0x02];
    expected_b2.extend_from_slice(&2u16.to_le_bytes());
    expected_b2.extend_from_slice(b"t1");
    expected_b2.extend_from_slice(b"ls\r");
    assert_eq!(b2.as_ref(), expected_b2.as_slice());
    assert_eq!(decode_frame(&b2).unwrap(), f2);

    // 3. Tag 0x03: PtyOutput -> [0x03][tab_id: str][seq: u64 LE][raw_bytes...]
    let f3 = WireFrame::PtyOutput {
        tab_id: "tab-a".to_string(),
        seq: 0x0102_0304_0506_0708,
        data: Bytes::from_static(b"\x1b[32mhi\x1b[0m"),
    };
    let b3 = encode_frame(&f3);
    let mut expected_b3 = vec![0x03];
    expected_b3.extend_from_slice(&5u16.to_le_bytes());
    expected_b3.extend_from_slice(b"tab-a");
    expected_b3.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
    expected_b3.extend_from_slice(b"\x1b[32mhi\x1b[0m");
    assert_eq!(b3.as_ref(), expected_b3.as_slice());
    assert_eq!(decode_frame(&b3).unwrap(), f3);

    // 4. Tag 0x04: PtyResizeEvent -> [0x04][tab_id: str][seq: u64 LE][cols: u16 LE][rows: u16 LE][cell_w_px: u32 LE][cell_h_px: u32 LE]
    let f4 = WireFrame::PtyResizeEvent {
        tab_id: "tab-a".to_string(),
        seq: 42,
        cols: 120,
        rows: 40,
        cell_w_px: 16,
        cell_h_px: 32,
    };
    let b4 = encode_frame(&f4);
    let mut expected_b4 = vec![0x04];
    expected_b4.extend_from_slice(&5u16.to_le_bytes());
    expected_b4.extend_from_slice(b"tab-a");
    expected_b4.extend_from_slice(&42u64.to_le_bytes());
    expected_b4.extend_from_slice(&120u16.to_le_bytes());
    expected_b4.extend_from_slice(&40u16.to_le_bytes());
    expected_b4.extend_from_slice(&16u32.to_le_bytes());
    expected_b4.extend_from_slice(&32u32.to_le_bytes());
    assert_eq!(b4.as_ref(), expected_b4.as_slice());
    assert_eq!(decode_frame(&b4).unwrap(), f4);
    // Trailing bytes on fixed-size PtyResizeEvent must be rejected
    let mut bad_b4 = expected_b4.clone();
    bad_b4.push(0x99);
    assert!(matches!(
        decode_frame(&bad_b4),
        Err(ProtocolError::TrailingBytes(1))
    ));

    // 5. Tag 0x05: SnapshotChunk -> [0x05][tab_id: str][sync_id: u64 LE][snapshot_seq: u64 LE][phase: u8][raw_bytes...]
    for (phase, phase_byte) in [
        (SnapshotPhase::Ready, 0u8),
        (SnapshotPhase::HistoryRecord, 1u8),
        (SnapshotPhase::Finish, 2u8),
    ] {
        let f5 = WireFrame::SnapshotChunk {
            tab_id: "t9".to_string(),
            sync_id: 99,
            snapshot_seq: 1000,
            phase,
            data: Bytes::from_static(b"snap"),
        };
        let b5 = encode_frame(&f5);
        let mut expected_b5 = vec![0x05];
        expected_b5.extend_from_slice(&2u16.to_le_bytes());
        expected_b5.extend_from_slice(b"t9");
        expected_b5.extend_from_slice(&99u64.to_le_bytes());
        expected_b5.extend_from_slice(&1000u64.to_le_bytes());
        expected_b5.push(phase_byte);
        expected_b5.extend_from_slice(b"snap");
        assert_eq!(b5.as_ref(), expected_b5.as_slice());
        assert_eq!(decode_frame(&b5).unwrap(), f5);
    }

    // Invalid phase byte rejected
    let mut bad_phase = vec![0x05];
    bad_phase.extend_from_slice(&1u16.to_le_bytes());
    bad_phase.extend_from_slice(b"t");
    bad_phase.extend_from_slice(&1u64.to_le_bytes());
    bad_phase.extend_from_slice(&2u64.to_le_bytes());
    bad_phase.push(3u8);
    assert!(matches!(
        decode_frame(&bad_phase),
        Err(ProtocolError::InvalidSnapshotPhase(3))
    ));

    // 6. Tag 0x06: FormatterSync -> [0x06][tab_id: str][sync_id: u64 LE][seq: u64 LE][cols: u16 LE][rows: u16 LE][raw_bytes...]
    let f6 = WireFrame::FormatterSync {
        tab_id: "web1".to_string(),
        sync_id: 7,
        seq: 88,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"\x1b[2Jhello"),
    };
    let b6 = encode_frame(&f6);
    let mut expected_b6 = vec![0x06];
    expected_b6.extend_from_slice(&4u16.to_le_bytes());
    expected_b6.extend_from_slice(b"web1");
    expected_b6.extend_from_slice(&7u64.to_le_bytes());
    expected_b6.extend_from_slice(&88u64.to_le_bytes());
    expected_b6.extend_from_slice(&80u16.to_le_bytes());
    expected_b6.extend_from_slice(&25u16.to_le_bytes());
    expected_b6.extend_from_slice(b"\x1b[2Jhello");
    assert_eq!(b6.as_ref(), expected_b6.as_slice());
    assert_eq!(decode_frame(&b6).unwrap(), f6);

    // Error cases on decode_frame
    assert!(matches!(decode_frame(&[]), Err(ProtocolError::EmptyFrame)));
    assert!(matches!(
        decode_frame(&[0x7f]),
        Err(ProtocolError::UnknownTag(0x7f))
    ));
    assert!(matches!(
        decode_frame(&[0x03, 0x05, 0x00, b'a']),
        Err(ProtocolError::Truncated { .. })
    ));

    // Async IPC framing: u32 LE length prefix + roundtrip + MAX_FRAME_LEN rejection
    let (mut client, mut server) = tokio::io::duplex(4096);
    write_ipc_frame(&mut client, &f3).await.unwrap();
    write_ipc_frame(&mut client, &f4).await.unwrap();
    client.shutdown().await.unwrap();

    assert_eq!(read_ipc_frame(&mut server).await.unwrap(), Some(f3.clone()));
    assert_eq!(read_ipc_frame(&mut server).await.unwrap(), Some(f4.clone()));
    assert_eq!(read_ipc_frame(&mut server).await.unwrap(), None);

    // Verify raw wire prefix is exact u32 LE length
    let mut raw_buf = Vec::new();
    write_ipc_frame(&mut raw_buf, &f2).await.unwrap();
    let expected_len = (b2.len() as u32).to_le_bytes();
    assert_eq!(&raw_buf[..4], &expected_len);
    assert_eq!(&raw_buf[4..], b2.as_ref());

    // Reject oversized IPC frame IMMEDIATELY from header (without reading body)
    let oversized_len = ((MAX_FRAME_LEN + 1) as u32).to_le_bytes();
    let mut cursor = std::io::Cursor::new(oversized_len.to_vec());
    assert!(matches!(
        read_ipc_frame(&mut cursor).await,
        Err(ProtocolError::FrameTooLarge { len }) if len == MAX_FRAME_LEN + 1
    ));

    // Reject oversized write_ipc_frame
    let huge = WireFrame::PtyOutput {
        tab_id: "t".to_string(),
        seq: 1,
        data: Bytes::from(vec![0u8; MAX_FRAME_LEN]),
    };
    let mut sink = Vec::new();
    assert!(matches!(
        write_ipc_frame(&mut sink, &huge).await,
        Err(ProtocolError::FrameTooLarge { .. })
    ));
    assert!(matches!(
        decode_frame(&encode_frame(&huge)),
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // Reject 0-length IPC frame, partial length header EOF, truncated body EOF, invalid UTF-8
    let mut zero_len = std::io::Cursor::new(0u32.to_le_bytes().to_vec());
    assert!(matches!(
        read_ipc_frame(&mut zero_len).await,
        Err(ProtocolError::EmptyFrame)
    ));
    let mut partial_hdr = std::io::Cursor::new(vec![1u8, 0]);
    assert!(matches!(
        read_ipc_frame(&mut partial_hdr).await,
        Err(ProtocolError::UnexpectedEof)
    ));
    let mut truncated_body = std::io::Cursor::new(vec![10, 0, 0, 0, 0x01, b'{']);
    assert!(matches!(
        read_ipc_frame(&mut truncated_body).await,
        Err(ProtocolError::UnexpectedEof)
    ));
    assert!(matches!(
        decode_frame(&[0x01, 0xff, 0xfe]),
        Err(ProtocolError::InvalidUtf8(_))
    ));
    assert!(matches!(
        decode_frame(&[0x02, 0x02, 0x00, 0xff, 0xfe]),
        Err(ProtocolError::InvalidUtf8(_))
    ));
    // Empty Finish snapshot chunk round-trips cleanly
    let finish_frame = WireFrame::SnapshotChunk {
        tab_id: "t1".to_string(),
        sync_id: 5,
        snapshot_seq: 12,
        phase: SnapshotPhase::Finish,
        data: Bytes::new(),
    };
    assert_eq!(decode_frame(&encode_frame(&finish_frame)).unwrap(), finish_frame);

    // SeqEventRing monotonic seq, ordered output+resize, and byte-capped eviction
    let mut ring = SeqEventRing::new(32);
    assert_eq!(ring.current_seq(), 0);
    assert_eq!(ring.events_since(0).unwrap(), vec![]);

    let s1 = ring.push_output(Bytes::from_static(b"0123456789")); // 10B, seq 1
    let s2 = ring.push_resize(100, 30, 8, 16); // 12B, seq 2 (total 22B)
    let s3 = ring.push_output(Bytes::from_static(b"abcdefghij")); // 10B, seq 3 (total 32B)
    assert_eq!((s1, s2, s3), (1, 2, 3));
    assert_eq!(ring.current_seq(), 3);

    let all = ring.events_since(0).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].seq, 1);
    assert_eq!(all[0].payload, SeqPayload::Output(Bytes::from_static(b"0123456789")));
    assert_eq!(all[1].seq, 2);
    assert_eq!(
        all[1].payload,
        SeqPayload::Resize {
            cols: 100,
            rows: 30,
            cell_w_px: 8,
            cell_h_px: 16,
        }
    );
    assert_eq!(all[2].seq, 3);
    assert_eq!(ring.events_since(3).unwrap(), vec![]);

    // Push 10B more -> total would be 42B > 32B, so seq 1 (10B) is evicted, leaving seq 2 + seq 3 + seq 4 (32B)
    let s4 = ring.push_output(Bytes::from_static(b"KLMNOPQRST"));
    assert_eq!(s4, 4);
    assert_eq!(
        ring.events_since(0),
        Err(RingOverflow {
            requested_after: 0,
            oldest_available: 2,
        })
    );
    let from_1 = ring.events_since(1).unwrap();
    assert_eq!(from_1.len(), 3);
    assert_eq!(from_1[0].seq, 2);
    assert_eq!(from_1[2].seq, 4);

    let from_2 = ring.events_since(2).unwrap();
    assert_eq!(from_2.len(), 2);
    assert_eq!(from_2[0].seq, 3);
    assert_eq!(from_2[1].seq, 4);

    // Asking for future seq returns overflow
    assert_eq!(
        ring.events_since(99),
        Err(RingOverflow {
            requested_after: 99,
            oldest_available: 2,
        })
    );

    // Single chunk larger than max_bytes clears ring and advances seq
    let s5 = ring.push_output(Bytes::from(vec![b'x'; 64]));
    assert_eq!(s5, 5);
    assert_eq!(ring.events_since(5).unwrap(), vec![]);
    assert!(ring.events_since(4).is_err());
}

#[test]
fn test_spoofed_proxy_headers_ignored_from_untrusted_peer() {
    let valid_pw = "super-secret-password-1234";
    assert!(valid_pw.len() >= MIN_REMOTE_PASSWORD_LEN);

    let untrusted_peer = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 55));
    let loopback_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let loopback_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let loopback_mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
    let trusted_proxy_ip = IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40));
    let cidr: IpNet = "10.20.0.0/16".parse().unwrap();

    // 1. TrustedProxy::parse validation
    assert_eq!(TrustedProxy::parse("none").unwrap(), TrustedProxy::None);
    assert_eq!(
        TrustedProxy::parse("Cloudflare").unwrap(),
        TrustedProxy::Cloudflare
    );
    assert_eq!(TrustedProxy::parse("xff:1").unwrap(), TrustedProxy::Xff(1));
    assert_eq!(TrustedProxy::parse("XFF:2").unwrap(), TrustedProxy::Xff(2));
    assert!(TrustedProxy::parse("xff:0").is_err());
    assert!(TrustedProxy::parse("xff:abc").is_err());
    assert!(TrustedProxy::parse("bogus").is_err());
    assert!(TrustedProxy::parse("代理模式").is_err());

    // 2. Cloudflare mode: untrusted peer forging CF-Connecting-IP / XFF / XFP is IGNORED
    let cf_guard = AuthGuard::new(valid_pw, TrustedProxy::Cloudflare, vec![cidr]);
    assert!(!cf_guard.is_trusted_proxy_peer(untrusted_peer));
    assert!(cf_guard.is_trusted_proxy_peer(loopback_v4));
    assert!(cf_guard.is_trusted_proxy_peer(loopback_v6));
    assert!(cf_guard.is_trusted_proxy_peer(loopback_mapped));
    assert!(cf_guard.is_trusted_proxy_peer(trusted_proxy_ip));

    assert_eq!(
        cf_guard.extract_client_ip(
            untrusted_peer,
            Some("198.51.100.1"),
            Some("198.51.100.2")
        ),
        untrusted_peer
    );
    assert!(!cf_guard.is_https_request(false, untrusted_peer, Some("https")));

    // Trusted peer (loopback or CIDR) honors CF-Connecting-IP & X-Forwarded-Proto
    assert_eq!(
        cf_guard.extract_client_ip(
            loopback_v4,
            Some("198.51.100.77"),
            Some("1.2.3.4, 5.6.7.8")
        ),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77))
    );
    assert!(cf_guard.is_https_request(false, loopback_v4, Some("https")));
    assert!(cf_guard.is_https_request(false, trusted_proxy_ip, Some("HTTPS")));

    // 3. Xff(1) mode: strips right trusted hop (peer), ignores left forged XFF entry
    let xff1_guard = AuthGuard::new(valid_pw, TrustedProxy::Xff(1), vec![cidr]);
    assert_eq!(
        xff1_guard.extract_client_ip(untrusted_peer, None, Some("1.2.3.4, 198.51.100.9")),
        untrusted_peer
    );
    assert_eq!(
        xff1_guard.extract_client_ip(loopback_v4, None, Some("1.2.3.4, 198.51.100.9")),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9))
    );
    assert_eq!(
        xff1_guard.extract_client_ip(trusted_proxy_ip, None, Some("198.51.100.9")),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9))
    );
    // Left-side spoofed proto under Xff(1): "https, http" -> proxy saw http
    assert!(!xff1_guard.is_https_request(false, loopback_v4, Some("https, http")));

    // Xff(2) mode: strips 2 trusted hops from right (peer + rightmost XFF entry)
    let xff2_guard = AuthGuard::new(valid_pw, TrustedProxy::Xff(2), vec![]);
    assert_eq!(
        xff2_guard.extract_client_ip(
            loopback_v4,
            None,
            Some("1.2.3.4, 198.51.100.9, 10.0.0.2")
        ),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9))
    );

    // 4. TrustedProxy::None: ignores ALL proxy headers even from loopback
    let none_guard = AuthGuard::new(valid_pw, TrustedProxy::None, vec![cidr]);
    assert_eq!(
        none_guard.extract_client_ip(
            loopback_v4,
            Some("198.51.100.77"),
            Some("198.51.100.88")
        ),
        loopback_v4
    );
    assert!(!none_guard.is_https_request(false, loopback_v4, Some("https")));
    assert!(none_guard.is_https_request(true, untrusted_peer, None));

    // 5. Per-IP sliding window (5 failures / 60s) — attacker cannot bypass by spoofing headers
    let t0 = Instant::now();
    for i in 0..5 {
        let ip = xff1_guard.extract_client_ip(
            untrusted_peer,
            Some(&format!("198.51.100.{}", i + 1)),
            Some(&format!("198.51.100.{}", i + 10)),
        );
        assert_eq!(ip, untrusted_peer);
        assert_eq!(
            xff1_guard.verify_password_at(ip, "wrong-password-1234", t0 + Duration::from_secs(i)),
            AuthResult::InvalidPassword
        );
    }
    // 6th attempt from same peer is rate-limited even with correct password
    match xff1_guard.verify_password_at(untrusted_peer, valid_pw, t0 + Duration::from_secs(10)) {
        AuthResult::RateLimited { retry_after_secs } => {
            assert!((49..=60).contains(&retry_after_secs));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    // After 60s window expires, valid password succeeds
    assert_eq!(
        xff1_guard.verify_password_at(untrusted_peer, valid_pw, t0 + Duration::from_secs(61)),
        AuthResult::Allowed
    );

    // 6. Global backoff (20 failures / 60s across distinct IPs)
    let global_guard = AuthGuard::new(valid_pw, TrustedProxy::None, vec![]);
    let tg = Instant::now();
    for ip_octet in 1u8..=5u8 {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, ip_octet));
        for _ in 0..4 {
            assert_eq!(
                global_guard.verify_password_at(ip, "bad-password-value", tg),
                AuthResult::InvalidPassword
            );
        }
    }
    // 6th brand-new IP is blocked by global backoff (20 failures reached)
    let fresh_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99));
    assert!(matches!(
        global_guard.verify_password_at(fresh_ip, valid_pw, tg + Duration::from_secs(5)),
        AuthResult::RateLimited { retry_after_secs } if retry_after_secs >= 55
    ));
    // After 60s, fresh IP can authenticate
    assert_eq!(
        global_guard.verify_password_at(fresh_ip, valid_pw, tg + Duration::from_secs(60)),
        AuthResult::Allowed
    );
}

#[test]
fn test_strict_origin_rejects_missing_and_cross_origin_and_remote_url_policy() {
    let valid_pw = "another-strong-secret-99";
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let untrusted = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));

    let xff1 = AuthGuard::new(valid_pw, TrustedProxy::Xff(1), vec![]);
    let none = AuthGuard::new(valid_pw, TrustedProxy::None, vec![]);

    // Missing / empty / null Origin MUST be rejected
    assert!(!none.validate_origin(None, Some("127.0.0.1:31577"), None, None, false, loopback));
    assert!(!none.validate_origin(Some(""), Some("127.0.0.1:31577"), None, None, false, loopback));
    assert!(!none.validate_origin(Some("   "), Some("127.0.0.1:31577"), None, None, false, loopback));
    assert!(!none.validate_origin(Some("null"), Some("127.0.0.1:31577"), None, None, false, loopback));

    // Same-origin direct loopback HTTP succeeds
    assert!(none.validate_origin(
        Some("http://127.0.0.1:31577"),
        Some("127.0.0.1:31577"),
        None,
        None,
        false,
        loopback
    ));
    // Default port normalization on HTTP (80) and HTTPS (443)
    assert!(none.validate_origin(
        Some("http://localhost:80"),
        Some("localhost"),
        None,
        None,
        false,
        loopback
    ));
    assert!(none.validate_origin(
        Some("http://[::1]:31577"),
        Some("[::1]:31577"),
        None,
        None,
        false,
        loopback
    ));

    // Trusted proxy HTTPS + X-Forwarded-Host + default port 443 normalization
    assert!(xff1.validate_origin(
        Some("https://term.example.com"),
        Some("127.0.0.1:31577"),
        Some("term.example.com"),
        Some("https"),
        false,
        loopback
    ));
    assert!(xff1.validate_origin(
        Some("https://term.example.com:443"),
        Some("127.0.0.1:31577"),
        Some("term.example.com"),
        Some("https"),
        false,
        loopback
    ));
    // Scheme mismatch (http vs https) rejected
    assert!(!xff1.validate_origin(
        Some("http://term.example.com"),
        Some("127.0.0.1:31577"),
        Some("term.example.com"),
        Some("https"),
        false,
        loopback
    ));
    // Cross-origin rejected
    assert!(!xff1.validate_origin(
        Some("https://evil.example.com"),
        Some("127.0.0.1:31577"),
        Some("term.example.com"),
        Some("https"),
        false,
        loopback
    ));
    // Untrusted peer forging X-Forwarded-Host & X-Forwarded-Proto cannot spoof Origin match
    assert!(!xff1.validate_origin(
        Some("https://evil.example.com"),
        Some("127.0.0.1:31577"),
        Some("evil.example.com"),
        Some("https"),
        false,
        untrusted
    ));
    // Under TrustedProxy::None, X-Forwarded-Host/Proto are ignored even from loopback
    assert!(!none.validate_origin(
        Some("https://term.example.com"),
        Some("127.0.0.1:31577"),
        Some("term.example.com"),
        Some("https"),
        false,
        loopback
    ));
    // Path / userinfo inside Origin rejected
    assert!(!none.validate_origin(
        Some("http://127.0.0.1:31577/login"),
        Some("127.0.0.1:31577"),
        None,
        None,
        false,
        loopback
    ));
    assert!(!none.validate_origin(
        Some("http://user@127.0.0.1:31577"),
        Some("127.0.0.1:31577"),
        None,
        None,
        false,
        loopback
    ));

    // Remote URL normalization policy
    // 1. Explicit https://term.example.com keeps 443 and does NOT append :31577
    let u1 = normalize_remote_host("https://term.example.com", false).unwrap();
    assert_eq!(u1.http_base, "https://term.example.com");
    assert_eq!(u1.ws_url, "wss://term.example.com/ws");
    assert!(!u1.is_loopback);
    assert!(u1.is_tls);

    // Explicit https://term.example.com:443 normalizes cleanly
    let u1b = normalize_remote_host("https://term.example.com:443/", false).unwrap();
    assert_eq!(u1b.http_base, "https://term.example.com");
    assert_eq!(u1b.ws_url, "wss://term.example.com/ws");

    // 2. Bare non-loopback host appends https://...:31577
    let u2 = normalize_remote_host("term.example.com", false).unwrap();
    assert_eq!(u2.http_base, "https://term.example.com:31577");
    assert_eq!(u2.ws_url, "wss://term.example.com:31577/ws");
    assert!(!u2.is_loopback);
    assert!(u2.is_tls);

    // Bare non-loopback with custom port keeps custom port under https
    let u2b = normalize_remote_host("term.example.com:8443", false).unwrap();
    assert_eq!(u2b.http_base, "https://term.example.com:8443");
    assert_eq!(u2b.ws_url, "wss://term.example.com:8443/ws");
    assert!(u2b.is_tls);

    // 3. Non-loopback plaintext http:// refused unless allow_insecure_http = true
    assert!(matches!(
        normalize_remote_host("http://term.example.com", false),
        Err(SecurityError::InsecureNonLoopbackHttp { .. })
    ));
    assert!(matches!(
        normalize_remote_host("ws://term.example.com:31577", false),
        Err(SecurityError::InsecureNonLoopbackHttp { .. })
    ));
    let u3 = normalize_remote_host("http://term.example.com", true).unwrap();
    assert_eq!(u3.http_base, "http://term.example.com");
    assert_eq!(u3.ws_url, "ws://term.example.com/ws");
    assert!(!u3.is_loopback);
    assert!(!u3.is_tls);

    // 4. Loopback hosts (127.0.0.1, localhost, [::1]) allow plaintext HTTP even when allow_insecure_http = false
    let u4 = normalize_remote_host("127.0.0.1:31577", false).unwrap();
    assert_eq!(u4.http_base, "http://127.0.0.1:31577");
    assert_eq!(u4.ws_url, "ws://127.0.0.1:31577/ws");
    assert!(u4.is_loopback);
    assert!(!u4.is_tls);

    let u5 = normalize_remote_host("localhost", false).unwrap();
    assert_eq!(u5.http_base, "http://localhost:31577");
    assert_eq!(u5.ws_url, "ws://localhost:31577/ws");
    assert!(u5.is_loopback);
    assert!(!u5.is_tls);

    let u6 = normalize_remote_host("http://localhost", false).unwrap();
    assert_eq!(u6.http_base, "http://localhost");
    assert_eq!(u6.ws_url, "ws://localhost/ws");
    assert!(u6.is_loopback);
    assert!(!u6.is_tls);

    let u7 = normalize_remote_host("[::1]", false).unwrap();
    assert_eq!(u7.http_base, "http://[::1]:31577");
    assert_eq!(u7.ws_url, "ws://[::1]:31577/ws");
    assert!(u7.is_loopback);
    assert!(!u7.is_tls);

    let u8 = normalize_remote_host("http://[::1]:31577", false).unwrap();
    assert_eq!(u8.http_base, "http://[::1]:31577");
    assert_eq!(u8.ws_url, "ws://[::1]:31577/ws");
    assert!(u8.is_loopback);
    assert!(!u8.is_tls);

    // Loopback host helper
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("localhost"));
    assert!(is_loopback_host("::1"));
    assert!(is_loopback_host("[::1]"));
    assert!(!is_loopback_host("0.0.0.0"));
    assert!(!is_loopback_host("term.example.com"));
}

#[test]
fn test_sessions_eviction_ttl_revocation_and_password_rotation() {
    assert_eq!(SESSION_TTL, Duration::from_secs(7 * 24 * 3600));
    assert_eq!(MAX_SESSIONS, 64);

    let guard = AuthGuard::new("initial-strong-password", TrustedProxy::None, vec![]);
    let t0 = Instant::now();

    // Issue 64 sessions
    let mut tokens = Vec::new();
    for i in 0..MAX_SESSIONS {
        let tok = guard.issue_session_at(t0 + Duration::from_secs(i as u64)).unwrap();
        // 32 random bytes base64url (no pad) = 43 chars
        assert_eq!(tok.len(), 43);
        assert!(tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        tokens.push(tok);
    }
    assert!(guard.validate_session_at(&tokens[0], t0 + Duration::from_secs(100)));

    // Issuing 65th evicts oldest (tokens[0])
    let tok65 = guard.issue_session_at(t0 + Duration::from_secs(100)).unwrap();
    assert!(!guard.validate_session_at(&tokens[0], t0 + Duration::from_secs(100)));
    assert!(guard.validate_session_at(&tokens[1], t0 + Duration::from_secs(100)));
    assert!(guard.validate_session_at(&tok65, t0 + Duration::from_secs(100)));

    // Single revocation
    assert!(guard.revoke_session(&tokens[1]));
    assert!(!guard.revoke_session(&tokens[1]));
    assert!(!guard.validate_session_at(&tokens[1], t0 + Duration::from_secs(100)));

    // 7-day TTL expiration
    assert!(guard.validate_session_at(
        &tok65,
        t0 + Duration::from_secs(100) + SESSION_TTL - Duration::from_secs(1)
    ));
    assert!(!guard.validate_session_at(&tok65, t0 + Duration::from_secs(100) + SESSION_TTL));

    // update_password revokes all existing sessions and switches accepted password
    let active_tok = guard.issue_session_at(t0).unwrap();
    assert!(guard.validate_session_at(&active_tok, t0));
    guard.update_password("rotated-strong-password-99");
    assert!(!guard.validate_session_at(&active_tok, t0));
    assert_eq!(
        guard.verify_password_at(IpAddr::V4(Ipv4Addr::LOCALHOST), "initial-strong-password", t0),
        AuthResult::InvalidPassword
    );
    assert_eq!(
        guard.verify_password_at(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "rotated-strong-password-99",
            t0
        ),
        AuthResult::Allowed
    );

    // Weak password (< 12 chars) is rejected by AuthGuard
    let weak = AuthGuard::new("short123", TrustedProxy::None, vec![]);
    assert!(!weak.has_valid_password());
    assert_eq!(
        weak.verify_password_at(IpAddr::V4(Ipv4Addr::LOCALHOST), "short123", t0),
        AuthResult::InvalidPassword
    );

    // Debug impl never leaks password or secrets
    let dbg = format!("{guard:?}");
    assert!(!dbg.contains("rotated-strong-password-99"));

    // revoke_all_sessions + cookie formatting/parsing helpers
    let _c1 = guard.issue_session_at(t0).unwrap();
    let _c2 = guard.issue_session_at(t0).unwrap();
    assert_eq!(guard.revoke_all_sessions(), 2);

    let set_cookie_tls = format_session_cookie("tok_abc", true);
    assert!(set_cookie_tls.contains(&format!("{SESSION_COOKIE_NAME}=tok_abc")));
    assert!(set_cookie_tls.contains("HttpOnly"));
    assert!(set_cookie_tls.contains("SameSite=Lax"));
    assert!(set_cookie_tls.contains("Secure"));
    let set_cookie_plain = format_session_cookie("tok_abc", false);
    assert!(!set_cookie_plain.contains("Secure"));
    let clear_cookie = format_clear_session_cookie(true);
    assert!(clear_cookie.contains("Max-Age=0"));
    assert_eq!(
        extract_session_cookie(&format!("foo=bar; {SESSION_COOKIE_NAME}=tok_abc; baz=1")),
        Some("tok_abc".to_string())
    );
    assert_eq!(extract_session_cookie("foo=bar"), None);

    // AuthGuard::from_config, bind_addr policy, IPv4-mapped IPv6 rate-limit equivalence, and ip:port in XFF
    let cfg_guard = AuthGuard::from_config(
        "strong-config-password-123",
        "xff:1",
        &["10.0.0.0/8".to_string()],
    )
    .unwrap();
    assert_eq!(
        cfg_guard.extract_client_ip(
            IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)),
            None,
            Some("1.1.1.1, 198.51.100.9:54321")
        ),
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9))
    );
    // IPv4-mapped IPv6 shares the same rate-limit bucket as canonical IPv4
    let v4 = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 50));
    let v4_mapped = IpAddr::V6(Ipv4Addr::new(198, 51, 100, 50).to_ipv6_mapped());
    for _ in 0..3 {
        assert_eq!(
            cfg_guard.verify_password_at(v4, "wrong-password-aaaa", t0),
            AuthResult::InvalidPassword
        );
    }
    for _ in 0..2 {
        assert_eq!(
            cfg_guard.verify_password_at(v4_mapped, "wrong-password-bbbb", t0),
            AuthResult::InvalidPassword
        );
    }
    assert!(matches!(
        cfg_guard.verify_password_at(v4, "strong-config-password-123", t0),
        AuthResult::RateLimited { .. }
    ));

    // Server bind_addr plaintext protection
    assert!(validate_remote_bind_addr("127.0.0.1", false).is_ok());
    assert!(validate_remote_bind_addr("::1", false).is_ok());
    assert!(validate_remote_bind_addr("localhost", false).is_ok());
    assert!(matches!(
        validate_remote_bind_addr("0.0.0.0", false),
        Err(SecurityError::InsecureNonLoopbackHttp { .. })
    ));
    assert!(validate_remote_bind_addr("0.0.0.0", true).is_ok());

    // Subpath, wss:///ws normalization, and invalid URL rejection
    let sub = normalize_remote_host("wss://term.example.com/app/ws", false).unwrap();
    assert_eq!(sub.http_base, "https://term.example.com/app");
    assert_eq!(sub.ws_url, "wss://term.example.com/app/ws");
    assert!(normalize_remote_host("", false).is_err());
    assert!(normalize_remote_host("ftp://term.example.com", false).is_err());
    assert!(normalize_remote_host("term.example.com:0", false).is_err());
    assert!(normalize_remote_host("https://user@term.example.com", false).is_err());
    assert!(normalize_remote_host("https://term.example.com?foo=1", false).is_err());
}

#[test]
fn test_control_json_roundtrip_and_authorization_helpers() {
    // ClientKind / ResizeReason authorization
    assert!(ResizeReason::WebInitialAttach.is_allowed_for(ClientKind::Web));
    assert!(ResizeReason::ManualFit.is_allowed_for(ClientKind::Web));
    assert!(!ResizeReason::DesktopFocus.is_allowed_for(ClientKind::Web));
    assert!(!ResizeReason::DesktopTabSwitch.is_allowed_for(ClientKind::Web));
    assert!(!ResizeReason::DesktopResize.is_allowed_for(ClientKind::Web));
    assert!(ResizeReason::DesktopFocus.is_allowed_for(ClientKind::LocalDesktop));
    assert!(ResizeReason::ManualFit.is_allowed_for(ClientKind::RemoteDesktop));

    // UpdateWorkspace double-option semantics: absent vs null vs string
    let absent: ClientControl =
        serde_json::from_str(r#"{"type":"update_workspace","workspace_id":"ws-1","color":"blue"}"#)
            .unwrap();
    assert_eq!(
        absent,
        ClientControl::UpdateWorkspace {
            workspace_id: "ws-1".to_string(),
            name: None,
            color: Some("blue".to_string()),
            icon: None,
        }
    );
    let explicit_null: ClientControl =
        serde_json::from_str(r#"{"type":"update_workspace","workspace_id":"ws-1","name":null}"#)
            .unwrap();
    assert_eq!(
        explicit_null,
        ClientControl::UpdateWorkspace {
            workspace_id: "ws-1".to_string(),
            name: Some(None),
            color: None,
            icon: None,
        }
    );
    let named: ClientControl =
        serde_json::from_str(r#"{"type":"update_workspace","workspace_id":"ws-1","name":"Work"}"#)
            .unwrap();
    assert_eq!(
        named,
        ClientControl::UpdateWorkspace {
            workspace_id: "ws-1".to_string(),
            name: Some(Some("Work".to_string())),
            color: None,
            icon: None,
        }
    );

    // Round-trip all ClientControl variants
    let client_msgs = vec![
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some("vt-1.1.0-aarch64-apple-darwin-nokitty".to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: true,
            initial_attach_size: Some(TabGridSize {
                cols: 120,
                rows: 40,
                cell_w_px: 16,
                cell_h_px: 32,
            }),
        },
        ClientControl::ListState,
        ClientControl::CreateWorkspace {
            name: Some("Agents".to_string()),
            color: "#89b4fa".to_string(),
            icon: "terminal".to_string(),
            cwd: Some("/tmp".to_string()),
            cols: Some(120),
            rows: Some(40),
            cell_w_px: Some(16),
            cell_h_px: Some(32),
            custom_title: None,
            initial_command: None,
        },
        ClientControl::UpdateWorkspace {
            workspace_id: "ws-1".to_string(),
            name: Some(None),
            color: None,
            icon: Some("code".to_string()),
        },
        ClientControl::DeleteWorkspace {
            workspace_id: "ws-1".to_string(),
        },
        ClientControl::CreateTab {
            workspace_id: "ws-1".to_string(),
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
        ClientControl::CloseTab {
            tab_id: "tab-1".to_string(),
        },
        ClientControl::ReopenClosedTab {
            workspace_id: Some("ws-1".to_string()),
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
        },
        ClientControl::RenameTab {
            tab_id: "tab-1".to_string(),
            custom_title: Some("claude".to_string()),
        },
        ClientControl::ReorderTab {
            workspace_id: "ws-1".to_string(),
            tab_id: "tab-1".to_string(),
            new_index: 2,
        },
        ClientControl::MoveTabToWorkspace {
            tab_id: "tab-1".to_string(),
            target_workspace_id: "ws-2".to_string(),
        },
        ClientControl::RestartTab {
            tab_id: "tab-1".to_string(),
        },
        ClientControl::ClearScrollback {
            tab_id: "tab-1".to_string(),
        },
        ClientControl::SoftResetTerminal {
            tab_id: "tab-1".to_string(),
        },
        ClientControl::ResetTerminal {
            tab_id: "tab-1".to_string(),
        },
        ClientControl::AttachTab {
            tab_id: "tab-1".to_string(),
            last_seq: Some(42),
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
        ClientControl::DetachTab {
            tab_id: "tab-1".to_string(),
        },
        ClientControl::ResizeTab {
            tab_id: "tab-1".to_string(),
            cols: 120,
            rows: 36,
            cell_w_px: 16,
            cell_h_px: 32,
            reason: ResizeReason::DesktopResize,
        },
        ClientControl::SetFocus {
            tab_id: Some("tab-1".to_string()),
            focused: true,
        },
        ClientControl::SetAppearance { dark: false },
        ClientControl::QueryServerStatus,
        ClientControl::RetryRemoteTunnel,
        ClientControl::RequestNewLocalWindow,
        ClientControl::Ping { nonce: 1234 },
        ClientControl::ClearHistoryCache,
        ClientControl::ShutdownServer,
    ];
    for msg in client_msgs {
        let frame = WireFrame::client_control(&msg).unwrap();
        let encoded = encode_frame(&frame);
        let decoded = decode_frame(&encoded).unwrap();
        let WireFrame::ControlJson(json) = decoded else {
            panic!("expected ControlJson");
        };
        let back: ClientControl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
    }

    // Round-trip all ServerControl variants
    let mut tab_sizes = BTreeMap::new();
    tab_sizes.insert(
        "tab-1".to_string(),
        TabGridSize {
            cols: 120,
            rows: 36,
            cell_w_px: 16,
            cell_h_px: 32,
        },
    );
    let server_msgs = vec![
        ServerControl::Welcome {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: "vt-1.1.0-aarch64-apple-darwin-nokitty".to_string(),
            server_version: "0.1.0".to_string(),
            server_pid: 4242,
            server_instance_id: "inst-a1b2c3d4".to_string(),
            resize_pull_scrollback: true,
            scrollback_max_bytes: 8 * 1024 * 1024,
            continuation_max_bytes: 65536,
            is_local: true,
            conpty_fallback: false,
            client_id: 1,
            search_url_template: Some("https://www.google.com/search?q={query}".to_string()),
            auto_attached_tab_id: Some("tab-1".to_string()),
            server_os: Some("macos".to_string()),
            max_attachment_bytes: Some(10 * 1024 * 1024),
            theme: None,
            host_config: None,
        },
        ServerControl::StateSnapshot {
            workspaces: vec![Workspace {
                id: "ws-1".to_string(),
                name: Some("Work".to_string()),
                color: "#89b4fa".to_string(),
                icon: "terminal".to_string(),
                tab_ids: vec!["tab-1".to_string()],
                last_active_tab_id: Some("tab-1".to_string()),
            }],
            tabs: vec![TabMeta {
                id: "tab-1".to_string(),
                workspace_id: "ws-1".to_string(),
                title: "zsh".to_string(),
                initial_title: None,
                custom_title: None,
                cwd: Some("/Users/dfbb".to_string()),
                shell: None,
                exit_state: TabExitState::Running,
                attention: false,
                agent_status: TabAgentStatus::None,
                runtime_status: Default::default(),
                cols: 120,
                rows: 36,
            }],
            tab_sizes,
            active_workspace_id: Some("ws-1".to_string()),
            closed_tab_count: 2,
        },
        ServerControl::TabResized {
            tab_id: "tab-1".to_string(),
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
            seq: 11,
        },
        ServerControl::TabExited {
            tab_id: "tab-1".to_string(),
            code: 137,
            signal: Some("SIGKILL".to_string()),
            auto_closed: false,
        },
        ServerControl::TabAttention {
            tab_id: "tab-1".to_string(),
            attention: true,
        },
        ServerControl::DesktopNotification {
            tab_id: "tab-1".to_string(),
            title: "Build done".to_string(),
            body: "All green".to_string(),
            subtitle: Some("project".to_string()),
            slot_id: Some("dorat-task-tab-1".to_string()),
            category: Some("task".to_string()),
        },
        ServerControl::TabReopened {
            workspace_id: "ws-1".to_string(),
            tab_id: "tab-2".to_string(),
            closed_tab_count: 1,
        },
        ServerControl::AttachmentUploaded {
            request_id: 99,
            tab_id: "tab-1".to_string(),
            remote_path: "/tmp/dorat-paste/paste-1.png".to_string(),
            escaped_path: "/tmp/dorat-paste/paste-1.png".to_string(),
        },
        ServerControl::AttachmentUploadFailed {
            request_id: 100,
            tab_id: "tab-1".to_string(),
            code: "too_large".to_string(),
            message: "too large".to_string(),
        },
        ServerControl::ClipboardWrite {
            tab_id: "tab-1".to_string(),
            text: "copied text".to_string(),
        },
        ServerControl::ResyncRequired {
            tab_id: "tab-1".to_string(),
            reason: "ring overflow".to_string(),
            oldest_available_seq: Some(500),
        },
        ServerControl::OpenNewWindow,
        ServerControl::ServerStatusReport {
            pid: 4242,
            version: "0.1.0".to_string(),
            vt_build_id: "vt-1.1.0-aarch64-apple-darwin-nokitty".to_string(),
            workspace_count: 1,
            tab_count: 2,
            local_clients: 1,
            remote_clients: 0,
            remote_enabled: true,
            remote_listen_addr: Some("127.0.0.1:31577".to_string()),
            conpty_fallback: false,
            uptime_secs: 99,
            remote_tunnel: RemoteTunnelState::Disabled,
            remote_tunnel_logs: Vec::new(),
        },
        ServerControl::RemoteTunnelStatus {
            state: RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::Cloudflare),
                public_url: "https://demo.trycloudflare.com:443".to_string(),
                edge_colo: Some("SJC".to_string()),
                rtt_ms: Some(38),
            },
            logs: vec![TunnelLogEntry {
                timestamp_secs: 1_733_980_000,
                level: TunnelLogLevel::Info,
                message: "Registered at edge colo SJC".to_string(),
            }],
        },
        ServerControl::Error {
            code: "forbidden".to_string(),
            message: "local only".to_string(),
        },
        ServerControl::Pong { nonce: 1234 },
    ];
    for msg in server_msgs {
        let frame = WireFrame::server_control(&msg).unwrap();
        let encoded = encode_frame(&frame);
        let decoded = decode_frame(&encoded).unwrap();
        let WireFrame::ControlJson(json) = decoded else {
            panic!("expected ControlJson");
        };
        let back: ServerControl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
    }

    // Legacy Welcome JSON omitting server_instance_id deserializes with empty default.
    let legacy_welcome_json = r#"{
        "type": "welcome",
        "protocol_version": 1,
        "vt_build_id": "vt-1.1.0-test",
        "server_version": "0.1.0",
        "server_pid": 999,
        "resize_pull_scrollback": true,
        "scrollback_max_bytes": 1048576,
        "continuation_max_bytes": 65536,
        "is_local": true,
        "client_id": 7
    }"#;
    let decoded_legacy: ServerControl = serde_json::from_str(legacy_welcome_json).unwrap();
    assert_eq!(
        decoded_legacy,
        ServerControl::Welcome {
            protocol_version: 1,
            vt_build_id: "vt-1.1.0-test".to_string(),
            server_version: "0.1.0".to_string(),
            server_pid: 999,
            server_instance_id: String::new(),
            resize_pull_scrollback: true,
            scrollback_max_bytes: 1_048_576,
            continuation_max_bytes: 65_536,
            is_local: true,
            conpty_fallback: false,
            client_id: 7,
            search_url_template: None,
            auto_attached_tab_id: None,
            server_os: None,
            max_attachment_bytes: None,
            theme: None,
            host_config: None,
        }
    );

    // Legacy StateSnapshot JSON omitting active_workspace_id and TabMeta.{cols,rows} deserializes cleanly.
    let legacy_snapshot_json = r##"{
        "type": "state_snapshot",
        "workspaces": [{
            "id": "ws-1",
            "name": "Legacy",
            "color": "#89b4fa",
            "icon": "terminal",
            "tab_ids": ["tab-1"],
            "last_active_tab_id": "tab-1"
        }],
        "tabs": [{
            "id": "tab-1",
            "workspace_id": "ws-1",
            "title": "zsh",
            "custom_title": null,
            "cwd": null,
            "exit_state": {"kind": "running"},
            "attention": false
        }]
    }"##;
    let decoded_legacy_snap: ServerControl = serde_json::from_str(legacy_snapshot_json).unwrap();
    match decoded_legacy_snap {
        ServerControl::StateSnapshot {
            tabs,
            active_workspace_id,
            ..
        } => {
            assert_eq!(active_workspace_id, None);
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[0].cols, 80);
            assert_eq!(tabs[0].rows, 25);
            assert_eq!(tabs[0].agent_status, TabAgentStatus::None);
        }
        other => panic!("expected StateSnapshot, got {other:?}"),
    }
}

#[test]
fn test_tab_status_control_frame_and_backward_compat_tab_meta() {
    let cases = [
        (TabAgentStatus::None, "none"),
        (TabAgentStatus::Idle, "idle"),
        (TabAgentStatus::Working, "working"),
        (TabAgentStatus::Done, "done"),
        (TabAgentStatus::Blocked, "blocked"),
        (TabAgentStatus::Error, "error"),
    ];
    for (status, wire_str) in cases {
        let msg = ServerControl::TabStatus {
            tab_id: "tab-1".to_string(),
            status,
            runtime_status: Default::default(),
        };
        let frame = WireFrame::server_control(&msg).unwrap();
        let encoded = encode_frame(&frame);
        let decoded = decode_frame(&encoded).unwrap();
        let WireFrame::ControlJson(json) = decoded else {
            panic!("expected ControlJson");
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "tab_status");
        assert_eq!(v["tab_id"], "tab-1");
        assert_eq!(v["status"], wire_str);

        let back: ServerControl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
    }

    // Legacy TabMeta JSON omitting agent_status defaults to TabAgentStatus::None.
    let legacy_tab_json = r#"{
        "id": "tab-legacy",
        "workspace_id": "ws-1",
        "title": "zsh",
        "custom_title": null,
        "cwd": null,
        "exit_state": {"kind": "running"},
        "attention": false
    }"#;
    let legacy_tab: TabMeta = serde_json::from_str(legacy_tab_json).unwrap();
    assert_eq!(legacy_tab.agent_status, TabAgentStatus::None);
    assert_eq!(TabAgentStatus::default(), TabAgentStatus::None);

    // TabMeta with explicit agent_status round-trips through JSON.
    let active_tab_json = r#"{
        "id": "tab-active",
        "workspace_id": "ws-1",
        "title": "codex",
        "custom_title": null,
        "cwd": null,
        "exit_state": {"kind": "running"},
        "attention": false,
        "agent_status": "blocked",
        "cols": 100,
        "rows": 30
    }"#;
    let active_tab: TabMeta = serde_json::from_str(active_tab_json).unwrap();
    assert_eq!(active_tab.agent_status, TabAgentStatus::Blocked);
}

#[test]
fn test_generate_remote_password_entropy_and_strength() {
    assert_eq!(REMOTE_PASSWORD_GENERATED_LEN, 32);

    let mut seen = HashSet::new();
    for _ in 0..16 {
        let pw = generate_remote_password().expect("CSPRNG password generation must succeed");
        assert_eq!(pw.len(), REMOTE_PASSWORD_GENERATED_LEN);
        assert!(
            pw.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "generated password must be URL-safe base64 ASCII: {pw:?}"
        );
        assert!(
            validate_password_strength(&pw).is_ok(),
            "generated password must satisfy validate_password_strength"
        );
        assert!(seen.insert(pw), "generated passwords must be unique");
    }
}

#[test]
fn test_parse_remote_host_with_token_and_fragment_hygiene() {
    // strip_url_fragment removes '#' and everything after it
    assert_eq!(
        strip_url_fragment("https://abc.trycloudflare.com/#token=secret-123"),
        "https://abc.trycloudflare.com/"
    );
    assert_eq!(
        strip_url_fragment("https://abc.trycloudflare.com"),
        "https://abc.trycloudflare.com"
    );
    assert_eq!(
        strip_url_fragment("https://abc.trycloudflare.com/#first#second"),
        "https://abc.trycloudflare.com/"
    );
    assert_eq!(strip_url_fragment("#token=secret"), "");

    // Generated URL-safe token stays verbatim in format_remote_url_with_token
    let generated = generate_remote_password().unwrap();
    let formatted_gen =
        format_remote_url_with_token("https://abc.trycloudflare.com///", &generated);
    assert_eq!(
        formatted_gen,
        format!("https://abc.trycloudflare.com:443/#token={generated}")
    );
    assert!(!formatted_gen.contains('%'));
    let (u_gen, t_gen) = parse_remote_host_with_token(&formatted_gen, false).unwrap();
    assert_eq!(u_gen.http_base, "https://abc.trycloudflare.com");
    assert_eq!(u_gen.ws_url, "wss://abc.trycloudflare.com/ws");
    assert!(u_gen.is_tls);
    assert!(!u_gen.is_loopback);
    assert_eq!(t_gen.as_deref(), Some(generated.as_str()));

    // Custom password with +, &, %, #, =, @, ~._- and UTF-8 percent-encodes uppercase and roundtrips
    let custom_pw = "Ab0._~-+&%#=@密码";
    let formatted_custom =
        format_remote_url_with_token("https://abc.trycloudflare.com/", custom_pw);
    assert_eq!(
        formatted_custom,
        "https://abc.trycloudflare.com:443/#token=Ab0._~-%2B%26%25%23%3D%40%E5%AF%86%E7%A0%81"
    );
    let (u_custom, t_custom) = parse_remote_host_with_token(&formatted_custom, false).unwrap();
    assert_eq!(u_custom.http_base, "https://abc.trycloudflare.com");
    assert_eq!(t_custom.as_deref(), Some(custom_pw));

    // Standard HTTPS with #token=
    let (u_https, t_https) =
        parse_remote_host_with_token("https://abc.trycloudflare.com/#token=my-secret-token-1234", false)
            .unwrap();
    assert_eq!(u_https.http_base, "https://abc.trycloudflare.com");
    assert_eq!(u_https.ws_url, "wss://abc.trycloudflare.com/ws");
    assert!(u_https.is_tls);
    assert!(!u_https.is_loopback);
    assert_eq!(t_https.as_deref(), Some("my-secret-token-1234"));

    // Loopback plaintext HTTP with #token= is allowed
    let (u_loop, t_loop) =
        parse_remote_host_with_token("http://127.0.0.1:7681/#token=local-secret-1234", false)
            .unwrap();
    assert_eq!(u_loop.http_base, "http://127.0.0.1:7681");
    assert_eq!(u_loop.ws_url, "ws://127.0.0.1:7681/ws");
    assert!(u_loop.is_loopback);
    assert!(!u_loop.is_tls);
    assert_eq!(t_loop.as_deref(), Some("local-secret-1234"));

    // Plain HTTPS without fragment -> None
    let (u_plain, t_plain) =
        parse_remote_host_with_token("https://abc.trycloudflare.com", false).unwrap();
    assert_eq!(u_plain.ws_url, "wss://abc.trycloudflare.com/ws");
    assert_eq!(t_plain, None);

    // Strictly percent-decodes ONCE (no double decoding) and accepts lowercase hex
    let (_, t_once) =
        parse_remote_host_with_token("https://abc.trycloudflare.com/#token=abc%252B%2bdef", false)
            .unwrap();
    assert_eq!(t_once.as_deref(), Some("abc%2B+def"));

    // Non-loopback plaintext HTTP with #token= MUST be rejected even when allow_insecure_http = true
    let err_insecure_allow =
        parse_remote_host_with_token("http://example.com:7681/#token=LEAK_CHECK_INSECURE", true)
            .unwrap_err();
    assert!(matches!(err_insecure_allow, SecurityError::InvalidRemoteUrl(..)));
    assert!(!err_insecure_allow.to_string().contains("LEAK_CHECK_INSECURE"));
    assert!(!format!("{err_insecure_allow:?}").contains("LEAK_CHECK_INSECURE"));

    let err_insecure_deny =
        parse_remote_host_with_token("http://example.com:7681/#token=LEAK_CHECK_PLAIN", false)
            .unwrap_err();
    assert!(matches!(
        err_insecure_deny,
        SecurityError::InsecureNonLoopbackHttp { .. }
    ));
    assert!(!err_insecure_deny.to_string().contains("LEAK_CHECK_PLAIN"));
    assert!(!format!("{err_insecure_deny:?}").contains("LEAK_CHECK_PLAIN"));

    // Invalid fragments / queries / malformed escapes / whitespace / control chars MUST fail AND never leak fragment
    let invalid_cases = [
        ("https://abc.trycloudflare.com/#other=LEAK_SECRET_01", "LEAK_SECRET_01"),
        ("https://abc.trycloudflare.com/?token=x#token=LEAK_SECRET_02", "LEAK_SECRET_02"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_03#extra", "LEAK_SECRET_03"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_04&extra=1", "LEAK_SECRET_04"),
        ("https://abc.trycloudflare.com/#extra=1&token=LEAK_SECRET_05", "LEAK_SECRET_05"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_06%2", "LEAK_SECRET_06"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_07%ZZ", "LEAK_SECRET_07"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_08%FF", "LEAK_SECRET_08"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_09%20space", "LEAK_SECRET_09"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_10%0Anewline", "LEAK_SECRET_10"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_11%00nul", "LEAK_SECRET_11"),
        ("https://abc.trycloudflare.com/#token=LEAK_SECRET_12 rawspace", "LEAK_SECRET_12"),
        ("ftp://abc.trycloudflare.com/#token=LEAK_SECRET_13", "LEAK_SECRET_13"),
    ];
    for (input, secret) in invalid_cases {
        let err = parse_remote_host_with_token(input, false)
            .expect_err(&format!("expected error for input {input}"));
        assert!(
            matches!(err, SecurityError::InvalidRemoteUrl(..)),
            "expected InvalidRemoteUrl for {input}, got {err:?}"
        );
        let disp = err.to_string();
        let dbg = format!("{err:?}");
        assert!(
            !disp.contains(secret) && !dbg.contains(secret),
            "SecurityError leaked fragment secret {secret}: display={disp}, debug={dbg}"
        );
    }

    // Empty query / empty fragment / empty token value rejected
    assert!(matches!(
        parse_remote_host_with_token("https://abc.trycloudflare.com/?token=x", false),
        Err(SecurityError::InvalidRemoteUrl(..))
    ));
    assert!(matches!(
        parse_remote_host_with_token("https://abc.trycloudflare.com/#", false),
        Err(SecurityError::InvalidRemoteUrl(..))
    ));
    assert!(matches!(
        parse_remote_host_with_token("https://abc.trycloudflare.com/#token=", false),
        Err(SecurityError::InvalidRemoteUrl(..))
    ));

    // Direct normalize_remote_host also strips fragment from SecurityError::InvalidRemoteUrl
    let direct_err =
        normalize_remote_host("https://abc.trycloudflare.com/#token=LEAK_DIRECT_99", false)
            .unwrap_err();
    assert!(!direct_err.to_string().contains("LEAK_DIRECT_99"));
    assert!(!format!("{direct_err:?}").contains("LEAK_DIRECT_99"));
}

#[test]
fn test_config_patch_debug_redacts_remote_password() {
    let secret = "super-secret-remote-password-9999";
    let patch = ConfigPatch::RemotePassword(secret.to_string());
    let dbg = format!("{patch:?}");
    let pretty = format!("{patch:#?}");
    assert_eq!(dbg, "RemotePassword(\"[REDACTED]\")");
    assert!(!dbg.contains(secret));
    assert!(!pretty.contains(secret));

    assert_eq!(
        format!("{:?}", ConfigPatch::RemoteEnabled(true)),
        "RemoteEnabled(true)"
    );
    assert_eq!(
        format!("{:?}", ConfigPatch::ResetAllKeybindings),
        "ResetAllKeybindings"
    );
}

fn make_temp_test_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "dorat-core-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn test_ensure_remote_password_populated() {
    let dir = make_temp_test_dir("ensure-pw");

    // 1. Empty password on writable (new) path -> generates 32-char password, writes file (0o600 on Unix)
    let cfg_path = dir.join("config.toml");
    let mut cfg = Config::default();
    assert!(cfg.remote.password.is_empty());
    let populated = ensure_remote_password_populated(&cfg_path, &mut cfg)
        .expect("writable config should populate remote password");
    assert!(populated);
    assert_eq!(cfg.remote.password.len(), REMOTE_PASSWORD_GENERATED_LEN);
    assert!(validate_password_strength(&cfg.remote.password).is_ok());

    let (reloaded, warnings) = load_config_lenient(&cfg_path);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(reloaded.remote.password, cfg.remote.password);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config with remote password must be 0o600");
    }

    // 2. Non-empty password -> returns Ok(false) and does NOT touch disk
    let untouched_path = dir.join("never-created.toml");
    let existing_pw = cfg.remote.password.clone();
    let populated_again = ensure_remote_password_populated(&untouched_path, &mut cfg)
        .expect("already populated password must return Ok(false)");
    assert!(!populated_again);
    assert_eq!(cfg.remote.password, existing_pw);
    assert!(
        !untouched_path.exists(),
        "non-empty password must not touch disk"
    );

    // 3. Read-only config.toml (0o444 on Unix / readonly) -> fail-closed PermissionDenied, password stays empty
    let ro_path = dir.join("readonly.toml");
    let ro_content = "[remote]\nenabled = true\npassword = \"\"\n";
    fs::write(&ro_path, ro_content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&ro_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_path, perms).unwrap();
    }

    let mut ro_cfg = Config::default();
    ro_cfg.remote.enabled = true;
    let ro_err = ensure_remote_password_populated(&ro_path, &mut ro_cfg)
        .expect_err("read-only config.toml MUST fail closed");
    match ro_err {
        ConfigWriteError::Io(e) => {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        }
        other => panic!("expected PermissionDenied Io error, got {other:?}"),
    }
    assert!(
        ro_cfg.remote.password.is_empty(),
        "failed population must leave cfg.remote.password empty"
    );
    assert_eq!(
        fs::read_to_string(&ro_path).unwrap(),
        ro_content,
        "read-only config.toml must remain untouched"
    );

    // Restore permissions so cleanup succeeds on all platforms
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = fs::metadata(&ro_path).unwrap().permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(&ro_path, perms);
    }

    // 4. Existing writable config.toml (0o644) with empty password & comments -> preserves comments and tightens to 0o600
    let existing_path = dir.join("existing.toml");
    let existing_content = "# keep my comment\n[remote]\nenabled = true\npassword = \"\"\n";
    fs::write(&existing_path, existing_content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&existing_path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let mut existing_cfg = Config::default();
    existing_cfg.remote.enabled = true;
    assert!(
        ensure_remote_password_populated(&existing_path, &mut existing_cfg)
            .expect("existing writable config should populate password")
    );
    assert_eq!(existing_cfg.remote.password.len(), REMOTE_PASSWORD_GENERATED_LEN);
    let updated_text = fs::read_to_string(&existing_path).unwrap();
    assert!(updated_text.contains("# keep my comment"));
    assert!(updated_text.contains(&existing_cfg.remote.password));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&existing_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "existing 0o644 config must be tightened to 0o600");
    }

    // 5. Invalid TOML syntax -> fail-closed SyntaxError, password stays empty, file untouched,
    //    and error text MUST NOT echo raw password lines from config.toml.
    let bad_path = dir.join("broken.toml");
    let bad_content = "[remote]\npassword = \"SECRET_PW\\q\"\nenabled = true\n";
    fs::write(&bad_path, bad_content).unwrap();
    let (_parsed_bad, bad_warnings) = dorat_core::config::parse_config_lenient(bad_content);
    assert!(
        bad_warnings.iter().any(|w| w.key == "<syntax>"),
        "expected <syntax> warning for malformed TOML"
    );
    for w in &bad_warnings {
        assert!(
            !w.message.contains("SECRET_PW"),
            "TOML parse warning leaked raw password line: {}",
            w.message
        );
    }
    let mut bad_cfg = Config::default();
    let bad_err = ensure_remote_password_populated(&bad_path, &mut bad_cfg)
        .expect_err("syntax-error config.toml MUST fail closed");
    assert!(matches!(bad_err, ConfigWriteError::SyntaxError(_)));
    assert!(
        !bad_err.to_string().contains("SECRET_PW"),
        "ConfigWriteError::SyntaxError leaked raw password line: {bad_err}"
    );
    assert!(bad_cfg.remote.password.is_empty());
    assert_eq!(fs::read_to_string(&bad_path).unwrap(), bad_content);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_remote_tunnel_protocol_roundtrip_and_backcompat() {
    assert_eq!(MAX_TUNNEL_LOG_ENTRIES, 40);
    assert_eq!(RemoteTunnelState::default(), RemoteTunnelState::Disabled);

    // ClientControl::RetryRemoteTunnel roundtrip & wire tag
    let retry_frame = WireFrame::client_control(&ClientControl::RetryRemoteTunnel).unwrap();
    let retry_decoded = decode_frame(&encode_frame(&retry_frame)).unwrap();
    let WireFrame::ControlJson(retry_json) = retry_decoded else {
        panic!("expected ControlJson");
    };
    let retry_val: serde_json::Value = serde_json::from_str(&retry_json).unwrap();
    assert_eq!(retry_val["type"], "retry_remote_tunnel");
    assert_eq!(
        serde_json::from_str::<ClientControl>(&retry_json).unwrap(),
        ClientControl::RetryRemoteTunnel
    );

    // All 5 TunnelStage snake_case values
    let stage_cases = [
        (TunnelStage::Provisioning, "provisioning"),
        (TunnelStage::DiscoveringEdge, "discovering_edge"),
        (TunnelStage::ConnectingQuic, "connecting_quic"),
        (TunnelStage::Registering, "registering"),
        (TunnelStage::Backoff, "backoff"),
    ];
    for (stage, expected_wire) in stage_cases {
        let s = serde_json::to_value(stage).unwrap();
        assert_eq!(s, expected_wire);
        assert_eq!(serde_json::from_value::<TunnelStage>(s).unwrap(), stage);
    }

    // All 5 RemoteTunnelState variants + optional fields omitted when None
    let state_cases = vec![
        RemoteTunnelState::Disabled,
        RemoteTunnelState::Connecting {
            stage: TunnelStage::ConnectingQuic,
            progress_pct: 65,
            detail: "Connecting QUIC...".to_string(),
        },
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://bright-otter.trycloudflare.com:443".to_string(),
            edge_colo: Some("SJC".to_string()),
            rtt_ms: Some(38),
        },
        RemoteTunnelState::Connected {
            provider: None,
            public_url: "https://bright-otter.trycloudflare.com:443".to_string(),
            edge_colo: None,
            rtt_ms: None,
        },
        RemoteTunnelState::Reconnecting {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: Some("https://bright-otter.trycloudflare.com:443".to_string()),
            stage: TunnelStage::Backoff,
            progress_pct: 40,
            attempt: 2,
            last_error: "QUIC handshake timed out".to_string(),
        },
        RemoteTunnelState::Reconnecting {
            provider: None,
            public_url: None,
            stage: TunnelStage::Provisioning,
            progress_pct: 15,
            attempt: 1,
            last_error: "HTTP 429".to_string(),
        },
        RemoteTunnelState::Error {
            message: "Unable to reach Cloudflare: timed out".to_string(),
            retry_in_secs: Some(60),
        },
        RemoteTunnelState::Error {
            message: "config.toml is read-only".to_string(),
            retry_in_secs: None,
        },
    ];

    let sample_logs = vec![
        TunnelLogEntry {
            timestamp_secs: 1_733_980_001,
            level: TunnelLogLevel::Info,
            message: "Requesting tunnel from api.trycloudflare.com...".to_string(),
        },
        TunnelLogEntry {
            timestamp_secs: 1_733_980_002,
            level: TunnelLogLevel::Warn,
            message: "EDUPCONN received, rotating edge IP".to_string(),
        },
        TunnelLogEntry {
            timestamp_secs: 1_733_980_003,
            level: TunnelLogLevel::Error,
            message: "QUIC handshake failed".to_string(),
        },
    ];

    for state in state_cases {
        let msg = ServerControl::RemoteTunnelStatus {
            state: state.clone(),
            logs: sample_logs.clone(),
        };
        let frame = WireFrame::server_control(&msg).unwrap();
        let decoded = decode_frame(&encode_frame(&frame)).unwrap();
        let WireFrame::ControlJson(json) = decoded else {
            panic!("expected ControlJson");
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "remote_tunnel_status");
        assert_eq!(v["logs"][0]["level"], "info");
        assert_eq!(v["logs"][1]["level"], "warn");
        assert_eq!(v["logs"][2]["level"], "error");
        let back: ServerControl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
    }

    // Verify optional fields are omitted when None
    let connected_min = serde_json::to_value(RemoteTunnelState::Connected {
        provider: None,
        public_url: "https://x.trycloudflare.com:443".to_string(),
        edge_colo: None,
        rtt_ms: None,
    })
    .unwrap();
    assert_eq!(connected_min["status"], "connected");
    assert!(connected_min.get("provider").is_none());
    assert!(connected_min.get("edge_colo").is_none());
    assert!(connected_min.get("rtt_ms").is_none());

    // Legacy ServerStatusReport JSON omitting remote_tunnel and remote_tunnel_logs
    let legacy_status_json = r#"{
        "type": "server_status_report",
        "pid": 1234,
        "version": "0.1.0",
        "vt_build_id": "vt-1.1.0-test",
        "workspace_count": 1,
        "tab_count": 3,
        "local_clients": 1,
        "remote_clients": 0,
        "remote_enabled": false,
        "remote_listen_addr": null,
        "conpty_fallback": false,
        "uptime_secs": 42
    }"#;
    let decoded_legacy: ServerControl = serde_json::from_str(legacy_status_json).unwrap();
    assert_eq!(
        decoded_legacy,
        ServerControl::ServerStatusReport {
            pid: 1234,
            version: "0.1.0".to_string(),
            vt_build_id: "vt-1.1.0-test".to_string(),
            workspace_count: 1,
            tab_count: 3,
            local_clients: 1,
            remote_clients: 0,
            remote_enabled: false,
            remote_listen_addr: None,
            conpty_fallback: false,
            uptime_secs: 42,
            remote_tunnel: RemoteTunnelState::Disabled,
            remote_tunnel_logs: Vec::new(),
        }
    );
}

#[test]
fn test_wire_packet_compression_batching_zip_bomb_and_server_shutting_down() {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::io::Write;

    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(TAG_COMPRESSED_DEFLATE, 0x80);
    assert_eq!(TAG_FRAME_BATCH, 0x81);
    assert_eq!(WIRE_COMPRESS_THRESHOLD_BYTES, 256);
    assert_eq!(MAX_WIRE_BATCH_FRAMES, 128);

    // 1. Small single frame (< 256 B) bypasses compression completely.
    let small = WireFrame::PtyOutput {
        tab_id: "tab-1".to_string(),
        seq: 1,
        data: Bytes::from_static(b"hello"),
    };
    let pkt_small = encode_wire_packet(std::slice::from_ref(&small), true).unwrap();
    assert_ne!(pkt_small[0], TAG_COMPRESSED_DEFLATE);
    assert_ne!(pkt_small[0], TAG_FRAME_BATCH);
    assert_eq!(decode_wire_packet(&pkt_small).unwrap(), vec![small.clone()]);

    // 2. Large compressible single frame compresses with 0x80 and round-trips.
    let big = WireFrame::PtyOutput {
        tab_id: "tab-1".to_string(),
        seq: 2,
        data: Bytes::from(vec![b'A'; 4096]),
    };
    let pkt_big_raw = encode_wire_packet(std::slice::from_ref(&big), false).unwrap();
    assert_ne!(pkt_big_raw[0], TAG_COMPRESSED_DEFLATE);
    let pkt_big_cmp = encode_wire_packet(std::slice::from_ref(&big), true).unwrap();
    assert_eq!(pkt_big_cmp[0], TAG_COMPRESSED_DEFLATE);
    assert!(pkt_big_cmp.len() < pkt_big_raw.len() / 4);
    assert_eq!(decode_wire_packet(&pkt_big_cmp).unwrap(), vec![big.clone()]);

    // 3. Multi-frame batch preserves exact seq ordering (uncompressed and compressed 0x80 -> 0x81).
    let batch: Vec<WireFrame> = (10..20)
        .map(|seq| WireFrame::PtyOutput {
            tab_id: "tab-1".to_string(),
            seq,
            data: Bytes::from(format!("line-{seq:04}-repeat-repeat-repeat-repeat\r\n")),
        })
        .collect();
    let pkt_batch_raw = encode_wire_packet(&batch, false).unwrap();
    assert_eq!(pkt_batch_raw[0], TAG_FRAME_BATCH);
    assert_eq!(decode_wire_packet(&pkt_batch_raw).unwrap(), batch);

    let pkt_batch_cmp = encode_wire_packet(&batch, true).unwrap();
    assert_eq!(pkt_batch_cmp[0], TAG_COMPRESSED_DEFLATE);
    assert!(pkt_batch_cmp.len() < pkt_batch_raw.len());
    assert_eq!(decode_wire_packet(&pkt_batch_cmp).unwrap(), batch);

    // 4. Reject empty frame slice and > MAX_WIRE_BATCH_FRAMES on encode.
    assert!(encode_wire_packet(&[], true).is_err());
    let too_many: Vec<WireFrame> = (0..=MAX_WIRE_BATCH_FRAMES)
        .map(|i| WireFrame::PtyInput {
            tab_id: "t".to_string(),
            data: Bytes::from(vec![b'a'; (i % 2) + 1]),
        })
        .collect();
    assert!(encode_wire_packet(&too_many, false).is_err());

    // 5. Zip-bomb / malformed 0x80 guards:
    // 5a. uncompressed_len == 0
    let mut bad_zero = vec![TAG_COMPRESSED_DEFLATE];
    bad_zero.extend_from_slice(&0u32.to_le_bytes());
    assert!(decode_wire_packet(&bad_zero).is_err());

    // 5b. uncompressed_len > MAX_FRAME_LEN
    let mut bad_huge = vec![TAG_COMPRESSED_DEFLATE];
    bad_huge.extend_from_slice(&((MAX_FRAME_LEN as u32) + 1).to_le_bytes());
    bad_huge.extend_from_slice(&[0x03, 0x00]);
    assert!(matches!(
        decode_wire_packet(&bad_huge),
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // 5c. Inflated output exceeds claimed uncompressed_len (zip-bomb lie)
    let actual_payload = encode_frame(&big);
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&actual_payload).unwrap();
    let deflated = enc.finish().unwrap();
    let mut bad_underclaim = vec![TAG_COMPRESSED_DEFLATE];
    bad_underclaim.extend_from_slice(&16u32.to_le_bytes());
    bad_underclaim.extend_from_slice(&deflated);
    assert!(decode_wire_packet(&bad_underclaim).is_err());

    // 5d. Inflated output shorter than claimed uncompressed_len
    let mut bad_overclaim = vec![TAG_COMPRESSED_DEFLATE];
    bad_overclaim.extend_from_slice(&((actual_payload.len() as u32) + 10).to_le_bytes());
    bad_overclaim.extend_from_slice(&deflated);
    assert!(decode_wire_packet(&bad_overclaim).is_err());

    // 5e. Trailing garbage bytes after valid deflate stream
    let mut bad_trailing_deflate = pkt_big_cmp.to_vec();
    bad_trailing_deflate.extend_from_slice(&[0xDE, 0xAD]);
    assert!(decode_wire_packet(&bad_trailing_deflate).is_err());

    // 5f. Nested 0x80 inside 0x80
    let mut enc_nested = DeflateEncoder::new(Vec::new(), Compression::fast());
    enc_nested.write_all(&pkt_big_cmp).unwrap();
    let deflated_nested = enc_nested.finish().unwrap();
    let mut nested_0x80 = vec![TAG_COMPRESSED_DEFLATE];
    nested_0x80.extend_from_slice(&(pkt_big_cmp.len() as u32).to_le_bytes());
    nested_0x80.extend_from_slice(&deflated_nested);
    assert!(decode_wire_packet(&nested_0x80).is_err());

    // 6. Malformed 0x81 batch guards:
    // 6a. count == 0
    let mut batch_zero = vec![TAG_FRAME_BATCH];
    batch_zero.extend_from_slice(&0u16.to_le_bytes());
    assert!(decode_wire_packet(&batch_zero).is_err());

    // 6b. count > MAX_WIRE_BATCH_FRAMES
    let mut batch_too_many = vec![TAG_FRAME_BATCH];
    batch_too_many.extend_from_slice(&((MAX_WIRE_BATCH_FRAMES as u16) + 1).to_le_bytes());
    assert!(decode_wire_packet(&batch_too_many).is_err());

    // 6c. Nested 0x81 inside 0x81
    let mut nested_batch = vec![TAG_FRAME_BATCH];
    nested_batch.extend_from_slice(&1u16.to_le_bytes());
    nested_batch.extend_from_slice(&(pkt_batch_raw.len() as u32).to_le_bytes());
    nested_batch.extend_from_slice(&pkt_batch_raw);
    assert!(decode_wire_packet(&nested_batch).is_err());

    // 6d. Nested 0x80 inside 0x81
    let mut compressed_in_batch = vec![TAG_FRAME_BATCH];
    compressed_in_batch.extend_from_slice(&1u16.to_le_bytes());
    compressed_in_batch.extend_from_slice(&(pkt_big_cmp.len() as u32).to_le_bytes());
    compressed_in_batch.extend_from_slice(&pkt_big_cmp);
    assert!(decode_wire_packet(&compressed_in_batch).is_err());

    // 6e. Trailing garbage bytes in 0x81 batch
    let mut batch_trailing = pkt_batch_raw.to_vec();
    batch_trailing.push(0x42);
    assert!(matches!(
        decode_wire_packet(&batch_trailing),
        Err(ProtocolError::TrailingBytes(1))
    ));

    // 7. Backwards-compatible Hello & Welcome JSON + ServerShuttingDown round-trip
    let legacy_hello: ClientControl = serde_json::from_str(
        r#"{"type":"hello","protocol_version":1,"client_kind":"remote_desktop"}"#,
    )
    .unwrap();
    assert_eq!(
        legacy_hello,
        ClientControl::Hello {
            protocol_version: 1,
            client_kind: ClientKind::RemoteDesktop,
            vt_build_id: None,
            supports_snapshot: false,
            dark: None,
            supports_compression: false,
            initial_attach_size: None,
        }
    );

    let shutting_down = ServerControl::ServerShuttingDown {
        reason: "host_stopped".to_string(),
    };
    let sd_json = serde_json::to_string(&shutting_down).unwrap();
    let sd_val: serde_json::Value = serde_json::from_str(&sd_json).unwrap();
    assert_eq!(sd_val["type"], "server_shutting_down");
    assert_eq!(sd_val["reason"], "host_stopped");
    assert_eq!(
        serde_json::from_str::<ServerControl>(&sd_json).unwrap(),
        shutting_down
    );

    // Omitted reason defaults to empty string
    let sd_default: ServerControl =
        serde_json::from_str(r#"{"type":"server_shutting_down"}"#).unwrap();
    assert_eq!(
        sd_default,
        ServerControl::ServerShuttingDown {
            reason: String::new(),
        }
    );
}

#[test]
fn test_create_tab_source_tab_id_roundtrip_and_backward_compat() {
    let msg = ClientControl::CreateTab {
        workspace_id: "ws-1".to_string(),
        source_tab_id: Some("tab-1".to_string()),
        cwd: Some("/Users/dev/dorat".to_string()),
        cols: Some(100),
        rows: Some(30),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: None,
        initial_command: None,
    };
    let frame = WireFrame::client_control(&msg).unwrap();
    let encoded = encode_frame(&frame);
    let decoded = decode_frame(&encoded).unwrap();
    let parsed = decoded.parse_client_control().unwrap().unwrap();
    assert_eq!(parsed, msg);

    let legacy_json = r#"{"type":"create_tab","workspace_id":"ws-1","cwd":null}"#;
    let legacy: ClientControl = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(
        legacy,
        ClientControl::CreateTab {
            workspace_id: "ws-1".to_string(),
            source_tab_id: None,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: None,
            initial_command: None,
        }
    );
}

#[test]
fn create_tab_and_workspace_ssh_fields_roundtrip_and_backward_compat() {
    assert_eq!(PROTOCOL_VERSION, 1);

    let plain_tab = ClientControl::CreateTab {
        workspace_id: "ws-1".to_string(),
        source_tab_id: None,
        cwd: None,
        cols: None,
        rows: None,
        cell_w_px: None,
        cell_h_px: None,
        custom_title: None,
        initial_command: None,
    };
    let plain_json = serde_json::to_string(&plain_tab).unwrap();
    assert!(!plain_json.contains("custom_title"));
    assert!(!plain_json.contains("initial_command"));

    let ssh_tab = ClientControl::CreateTab {
        workspace_id: "ws-1".to_string(),
        source_tab_id: None,
        cwd: None,
        cols: Some(120),
        rows: Some(40),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: Some("Prod API".to_string()),
        initial_command: Some("ssh user@host".to_string()),
    };
    let back_tab: ClientControl =
        serde_json::from_str(&serde_json::to_string(&ssh_tab).unwrap()).unwrap();
    assert_eq!(back_tab, ssh_tab);

    let ssh_ws = ClientControl::CreateWorkspace {
        name: Some("SSH".to_string()),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        cwd: None,
        cols: None,
        rows: None,
        cell_w_px: None,
        cell_h_px: None,
        custom_title: Some("Prod API".to_string()),
        initial_command: Some("ssh user@host".to_string()),
    };
    let back_ws: ClientControl =
        serde_json::from_str(&serde_json::to_string(&ssh_ws).unwrap()).unwrap();
    assert_eq!(back_ws, ssh_ws);

    let legacy_ws: ClientControl =
        serde_json::from_str(r#"{"type":"create_workspace"}"#).unwrap();
    assert!(matches!(
        legacy_ws,
        ClientControl::CreateWorkspace {
            custom_title: None,
            initial_command: None,
            ..
        }
    ));
}

#[test]
fn test_desktop_notification_optional_fields_backward_compat() {
    assert_eq!(PROTOCOL_VERSION, 1);

    let legacy = r#"{"type":"desktop_notification","tab_id":"t1","title":"T","body":"B"}"#;
    let parsed: ServerControl = serde_json::from_str(legacy).unwrap();
    assert_eq!(
        parsed,
        ServerControl::DesktopNotification {
            tab_id: "t1".to_string(),
            title: "T".to_string(),
            body: "B".to_string(),
            subtitle: None,
            slot_id: None,
            category: None,
        }
    );
    let reserialized = serde_json::to_string(&parsed).unwrap();
    assert!(!reserialized.contains("subtitle"));
    assert!(!reserialized.contains("slot_id"));
    assert!(!reserialized.contains("category"));

    let rich = ServerControl::DesktopNotification {
        tab_id: "t1".to_string(),
        title: "Claude Code needs input".to_string(),
        body: "Approve tool call?".to_string(),
        subtitle: Some("dorat".to_string()),
        slot_id: Some("dorat-agent-t1".to_string()),
        category: Some("agent".to_string()),
    };
    let roundtrip: ServerControl =
        serde_json::from_str(&serde_json::to_string(&rich).unwrap()).unwrap();
    assert_eq!(roundtrip, rich);
}

#[test]
fn test_attachment_upload_wire_frame_and_reopen_closed_tab_backward_compat() {
    use bytes::Bytes;
    use dorat_core::protocol::{
        MAX_FRAME_LEN, ProtocolError, TAG_ATTACHMENT_UPLOAD, try_encode_frame,
    };

    assert_eq!(TAG_ATTACHMENT_UPLOAD, 0x07);
    let payload = Bytes::from_static(b"\x89PNG\r\n\x1a\nfake-png-body");
    let frame = WireFrame::AttachmentUpload {
        request_id: 0x0102_0304_0506_0708,
        tab_id: "tab-42".to_string(),
        filename_hint: "screen.png".to_string(),
        data: payload.clone(),
    };
    let encoded = try_encode_frame(&frame).unwrap();
    assert_eq!(encoded[0], TAG_ATTACHMENT_UPLOAD);
    let decoded = decode_frame(&encoded).unwrap();
    assert_eq!(decoded, frame);

    let oversized = WireFrame::AttachmentUpload {
        request_id: 1,
        tab_id: "t".to_string(),
        filename_hint: "a.png".to_string(),
        data: Bytes::from(vec![0u8; MAX_FRAME_LEN]),
    };
    assert!(matches!(
        try_encode_frame(&oversized),
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // ReopenClosedTab minimal JSON backward compatibility.
    let reopen: ClientControl = serde_json::from_str(r#"{"type":"reopen_closed_tab"}"#).unwrap();
    assert_eq!(
        reopen,
        ClientControl::ReopenClosedTab {
            workspace_id: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
        }
    );

    let legacy_snap = r#"{"type":"state_snapshot","workspaces":[],"tabs":[]}"#;
    let parsed_snap: ServerControl = serde_json::from_str(legacy_snap).unwrap();
    assert!(matches!(
        parsed_snap,
        ServerControl::StateSnapshot {
            closed_tab_count: 0,
            ..
        }
    ));
}

#[test]
fn test_format_remote_url_with_token_enforces_explicit_ports() {
    assert_eq!(
        format_remote_url_with_token("https://demo.trycloudflare.com", "pw"),
        "https://demo.trycloudflare.com:443/#token=pw"
    );
    let tunnl_formatted = format_remote_url_with_token("https://demo.tunnl.gg///", "pw");
    assert_eq!(tunnl_formatted, "https://demo.tunnl.gg:443/#token=pw");
    assert_eq!(
        format_remote_url_with_token("https://demo.example.com:8443/", "pw"),
        "https://demo.example.com:8443/#token=pw"
    );
    assert_eq!(
        format_remote_url_with_token("http://127.0.0.1", "pw"),
        "http://127.0.0.1:80/#token=pw"
    );
    assert_eq!(
        format_remote_url_with_token("http://[::1]", "pw"),
        "http://[::1]:80/#token=pw"
    );
    assert_eq!(
        format_remote_url_with_token("http://[::1]:7681/", "pw"),
        "http://[::1]:7681/#token=pw"
    );

    let (parsed, token) = parse_remote_host_with_token(&tunnl_formatted, false).unwrap();
    assert_eq!(parsed.http_base, "https://demo.tunnl.gg");
    assert_eq!(parsed.ws_url, "wss://demo.tunnl.gg/ws");
    assert_eq!(token.as_deref(), Some("pw"));
}

#[test]
fn test_tunnel_provider_serde_and_legacy_deserialization() {
    let cases = [
        (TunnelProvider::Cloudflare, "cloudflare", "Cloudflare"),
        (TunnelProvider::TunnlGg, "tunnl_gg", "tunnl.gg"),
        (TunnelProvider::TunlOnline, "tunl_online", "tunl.online"),
        (TunnelProvider::LocalhostRun, "localhost_run", "localhost.run"),
    ];
    for (provider, wire, display) in cases {
        assert_eq!(provider.display_name(), display);
        let serialized = serde_json::to_value(provider).unwrap();
        assert_eq!(serialized, wire);
        assert_eq!(
            serde_json::from_value::<TunnelProvider>(serialized).unwrap(),
            provider
        );
    }

    // Legacy Connected JSON without `provider` deserializes with `provider: None`.
    let legacy_connected: RemoteTunnelState =
        serde_json::from_str(r#"{"status":"connected","public_url":"https://x.trycloudflare.com"}"#)
            .unwrap();
    assert_eq!(
        legacy_connected,
        RemoteTunnelState::Connected {
            provider: None,
            public_url: "https://x.trycloudflare.com".to_string(),
            edge_colo: None,
            rtt_ms: None,
        }
    );

    // Serializing `provider: None` omits the `"provider"` JSON key.
    let omitted = serde_json::to_value(&legacy_connected).unwrap();
    assert!(omitted.get("provider").is_none());

    // Legacy Reconnecting JSON without `provider` also deserializes with `provider: None`.
    let legacy_reconnecting: RemoteTunnelState = serde_json::from_str(
        r#"{"status":"reconnecting","stage":"backoff","progress_pct":40,"attempt":1,"last_error":"timeout"}"#,
    )
    .unwrap();
    assert_eq!(
        legacy_reconnecting,
        RemoteTunnelState::Reconnecting {
            provider: None,
            public_url: None,
            stage: TunnelStage::Backoff,
            progress_pct: 40,
            attempt: 1,
            last_error: "timeout".to_string(),
        }
    );
    let omitted_reconn = serde_json::to_value(&legacy_reconnecting).unwrap();
    assert!(omitted_reconn.get("provider").is_none());

    // Explicit `provider: Some(...)` serializes with snake_case value.
    let with_provider = serde_json::to_value(RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::TunnlGg),
        public_url: "https://demo.tunnl.gg:443".to_string(),
        edge_colo: None,
        rtt_ms: Some(42),
    })
    .unwrap();
    assert_eq!(with_provider["provider"], "tunnl_gg");
}

#[test]
fn test_remote_host_config_protocol_roundtrip_and_security_boundary() {
    use dorat_core::config::{
        Config, ConfigPatch, HistoryConfig, MAX_SCROLLBACK_MAX_BYTES, NotificationPolicy,
        NotificationsConfig, SshHostConfig, TaskDetectionConfig, TaskFamily,
    };
    use dorat_core::protocol::{
        ClientControl, HostConfigPatchError, MAX_REMOTE_SSH_HOSTS, RemoteHostConfig,
        RemoteHostConfigPatch, ServerControl, WireFrame,
    };

    let host_cfg = RemoteHostConfig {
        shell: Some("/bin/zsh".to_string()),
        scrollback_max_bytes: 16 * 1024 * 1024,
        high_output_threshold_bytes_per_sec: 128 * 1024,
        history: HistoryConfig {
            enabled: true,
            encrypt_scrollback: true,
            screen_max_lines: 8000,
            shell_max_entries: 3000,
        },
        notifications: NotificationsConfig {
            agent_policy: NotificationPolicy::BlockedAndDone,
            task_policy: NotificationPolicy::Off,
            include_prompt_summary: false,
        },
        tasks: TaskDetectionConfig {
            enabled: true,
            prompts: true,
            tests: false,
            builds: true,
            infra: false,
            transfers: true,
        },
        ssh_hosts: vec![SshHostConfig {
            title: "Prod".to_string(),
            command: "ssh root@prod.internal".to_string(),
        }],
        history_dir_display: Some("/var/lib/dorat/history".to_string()),
    };

    // Round-trip HostConfigChanged and UpdateHostConfig frames.
    let changed = ServerControl::HostConfigChanged {
        config: host_cfg.clone(),
    };
    let frame = WireFrame::server_control(&changed).unwrap();
    assert_eq!(frame.parse_server_control().unwrap(), Some(changed));

    let patches = vec![
        RemoteHostConfigPatch::Shell(Some("/bin/bash".to_string())),
        RemoteHostConfigPatch::ScrollbackMaxBytes(4 * 1024 * 1024),
        RemoteHostConfigPatch::HistoryEnabled(false),
        RemoteHostConfigPatch::HistoryEncryptScrollback(true),
        RemoteHostConfigPatch::HistoryScreenMaxLines(2500),
        RemoteHostConfigPatch::HistoryShellMaxEntries(1500),
        RemoteHostConfigPatch::AgentNotificationPolicy(NotificationPolicy::Off),
        RemoteHostConfigPatch::TaskNotificationPolicy(NotificationPolicy::BlockedAndDone),
        RemoteHostConfigPatch::IncludePromptSummary(false),
        RemoteHostConfigPatch::TaskDetectionEnabled(false),
        RemoteHostConfigPatch::TaskFamilyEnabled {
            family: TaskFamily::Builds,
            enabled: false,
        },
        RemoteHostConfigPatch::SshHosts(vec![SshHostConfig {
            title: "Staging".to_string(),
            command: "ssh deploy@staging".to_string(),
        }]),
    ];
    let update = ClientControl::UpdateHostConfig {
        patches: patches.clone(),
    };
    let up_frame = WireFrame::client_control(&update).unwrap();
    assert_eq!(up_frame.parse_client_control().unwrap(), Some(update));

    // Security boundary: client-local and remote-auth patches MUST NOT convert into RemoteHostConfigPatch.
    assert!(RemoteHostConfigPatch::from_config_patch(&ConfigPatch::RemotePassword("secret".into())).is_none());
    assert!(RemoteHostConfigPatch::from_config_patch(&ConfigPatch::RemoteEnabled(false)).is_none());
    assert!(RemoteHostConfigPatch::from_config_patch(&ConfigPatch::RemotePort(12345)).is_none());
    assert!(RemoteHostConfigPatch::from_config_patch(&ConfigPatch::Theme("Dracula".into())).is_none());
    assert!(RemoteHostConfigPatch::from_config_patch(&ConfigPatch::FontSize(18.0)).is_none());
    assert!(RemoteHostConfigPatch::from_config_patch(&ConfigPatch::ResetAllKeybindings).is_none());

    // Validation rejects control chars, out-of-range sizes, invalid SSH entries, and oversized SSH lists.
    assert_eq!(
        RemoteHostConfigPatch::Shell(Some("/bin/zsh\nrm -rf /".to_string()))
            .validate()
            .unwrap_err(),
        HostConfigPatchError::ShellControlChars
    );
    assert_eq!(
        RemoteHostConfigPatch::ScrollbackMaxBytes(MAX_SCROLLBACK_MAX_BYTES + 1)
            .validate()
            .unwrap_err(),
        HostConfigPatchError::ScrollbackTooLarge
    );
    assert_eq!(
        RemoteHostConfigPatch::SshHosts(vec![SshHostConfig {
            title: "".to_string(),
            command: "ssh host".to_string(),
        }])
        .validate()
        .unwrap_err(),
        HostConfigPatchError::InvalidSshHost(dorat_core::config::SshHostValidationError::Empty)
    );
    assert_eq!(
        RemoteHostConfigPatch::SshHosts(
            (0..=MAX_REMOTE_SSH_HOSTS)
                .map(|i| SshHostConfig {
                    title: format!("h{i}"),
                    command: "ssh h".to_string(),
                })
                .collect()
        )
        .validate()
        .unwrap_err(),
        HostConfigPatchError::TooManySshHosts
    );

    // apply_to_config overlays A-class fields without clobbering local-only fields.
    let mut local = Config {
        theme: "LocalOnlyTheme".to_string(),
        font_size: 17.5,
        ..Default::default()
    };
    host_cfg.apply_to_config(&mut local);
    assert_eq!(local.theme, "LocalOnlyTheme");
    assert_eq!(local.font_size, 17.5);
    assert_eq!(local.shell.as_deref(), Some("/bin/zsh"));
    assert_eq!(local.ssh_hosts.len(), 1);
    assert_eq!(local.ssh_hosts[0].title, "Prod");
}

#[test]
fn test_host_config_patch_error_display_matches_v0_1_12() {
    use dorat_core::config::{
        MAX_HISTORY_SCREEN_MAX_LINES, MAX_HISTORY_SHELL_MAX_ENTRIES, MAX_SCROLLBACK_MAX_BYTES,
        SshHostValidationError,
    };
    use dorat_core::protocol::{
        HostConfigPatchError, MAX_REMOTE_HOST_CONFIG_PATCHES, MAX_REMOTE_SHELL_PATH_BYTES,
        MAX_REMOTE_SSH_HOSTS,
    };

    assert_eq!(
        HostConfigPatchError::ShellTooLong.to_string(),
        format!("shell path exceeds maximum length ({MAX_REMOTE_SHELL_PATH_BYTES} bytes)")
    );
    assert_eq!(
        HostConfigPatchError::ShellControlChars.to_string(),
        "shell path must not contain control characters"
    );
    assert_eq!(
        HostConfigPatchError::ScrollbackTooLarge.to_string(),
        format!("scrollback_max_bytes exceeds maximum ({MAX_SCROLLBACK_MAX_BYTES})")
    );
    assert_eq!(
        HostConfigPatchError::HistoryScreenLinesTooLarge.to_string(),
        format!("history.screen_max_lines exceeds maximum ({MAX_HISTORY_SCREEN_MAX_LINES})")
    );
    assert_eq!(
        HostConfigPatchError::HistoryShellEntriesTooLarge.to_string(),
        format!("history.shell_max_entries exceeds maximum ({MAX_HISTORY_SHELL_MAX_ENTRIES})")
    );
    assert_eq!(
        HostConfigPatchError::TooManySshHosts.to_string(),
        format!("ssh_hosts exceeds maximum count ({MAX_REMOTE_SSH_HOSTS})")
    );
    assert_eq!(
        HostConfigPatchError::InvalidSshHost(SshHostValidationError::InvalidChars).to_string(),
        "invalid ssh host entry: InvalidChars"
    );
    assert_eq!(
        HostConfigPatchError::BatchTooLarge.to_string(),
        format!("UpdateHostConfig patch batch exceeds maximum ({MAX_REMOTE_HOST_CONFIG_PATCHES})")
    );
}

#[test]
fn test_host_config_patch_validate_batch_and_normalization() {
    use dorat_core::config::{
        MAX_HISTORY_SCREEN_MAX_LINES, MAX_HISTORY_SHELL_MAX_ENTRIES, SshHostConfig,
        SshHostValidationError,
    };
    use dorat_core::protocol::{
        HostConfigPatchError, MAX_REMOTE_HOST_CONFIG_PATCHES, MAX_REMOTE_SHELL_PATH_BYTES,
        RemoteHostConfigPatch,
    };

    assert_eq!(
        RemoteHostConfigPatch::Shell(Some("a".repeat(MAX_REMOTE_SHELL_PATH_BYTES + 1)))
            .validate()
            .unwrap_err(),
        HostConfigPatchError::ShellTooLong
    );
    assert_eq!(
        RemoteHostConfigPatch::HistoryScreenMaxLines(MAX_HISTORY_SCREEN_MAX_LINES + 1)
            .validate()
            .unwrap_err(),
        HostConfigPatchError::HistoryScreenLinesTooLarge
    );
    assert_eq!(
        RemoteHostConfigPatch::HistoryShellMaxEntries(MAX_HISTORY_SHELL_MAX_ENTRIES + 1)
            .validate()
            .unwrap_err(),
        HostConfigPatchError::HistoryShellEntriesTooLarge
    );
    assert_eq!(
        RemoteHostConfigPatch::SshHosts(vec![SshHostConfig {
            title: "bad\nname".to_string(),
            command: "ssh host".to_string(),
        }])
        .validate()
        .unwrap_err(),
        HostConfigPatchError::InvalidSshHost(SshHostValidationError::InvalidChars)
    );

    let normalized_shell = RemoteHostConfigPatch::Shell(Some("  /bin/fish  ".to_string()))
        .validate()
        .unwrap()
        .into_wire_patch();
    assert_eq!(
        normalized_shell,
        RemoteHostConfigPatch::Shell(Some("/bin/fish".to_string()))
    );

    let empty_shell = RemoteHostConfigPatch::Shell(Some("   ".to_string()))
        .validate()
        .unwrap()
        .into_wire_patch();
    assert_eq!(empty_shell, RemoteHostConfigPatch::Shell(None));

    let oversized_batch = (0..=MAX_REMOTE_HOST_CONFIG_PATCHES)
        .map(|_| RemoteHostConfigPatch::HistoryEnabled(true))
        .collect();
    assert_eq!(
        RemoteHostConfigPatch::validate_batch(oversized_batch).unwrap_err(),
        HostConfigPatchError::BatchTooLarge
    );

    let first_err = RemoteHostConfigPatch::validate_batch(vec![
        RemoteHostConfigPatch::HistoryEnabled(true),
        RemoteHostConfigPatch::Shell(Some("/bin/sh\x07".to_string())),
        RemoteHostConfigPatch::ScrollbackMaxBytes(usize::MAX),
    ])
    .unwrap_err();
    assert_eq!(first_err, HostConfigPatchError::ShellControlChars);
}

#[test]
fn test_host_config_patch_optimistic_apply_commutes_with_toml_persist_reload() {
    use dorat_core::config::{
        Config, MAX_HISTORY_SCREEN_MAX_LINES, MAX_HISTORY_SHELL_MAX_ENTRIES,
        MAX_SCROLLBACK_MAX_BYTES, MAX_SSH_HOST_COMMAND_BYTES, MAX_SSH_HOST_TITLE_CHARS,
        NotificationPolicy, SshHostConfig, TaskFamily, load_config_lenient,
        update_config_in_place_batch,
    };
    use dorat_core::protocol::{
        MAX_REMOTE_SHELL_PATH_BYTES, RemoteHostConfig, RemoteHostConfigPatch,
    };

    struct XorShift64(u64);
    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
        fn gen_bool(&mut self) -> bool {
            self.next_u64() & 1 == 1
        }
    }

    const ALPHABET: &[char] = &[
        'a', 'Z', '0', '/', '-', '_', '.', ':', '@', ' ', '"', '\'', '\\', '#', '[', ']', '=',
        'é', '中',
    ];

    fn gen_printable_string(
        rng: &mut XorShift64,
        max_bytes: usize,
        max_chars: usize,
        require_non_empty_trim: bool,
    ) -> String {
        let target_chars = if require_non_empty_trim {
            1 + rng.gen_range(max_chars.min(48))
        } else {
            rng.gen_range(max_chars.min(48) + 1)
        };
        let mut s = String::new();
        for _ in 0..target_chars {
            let ch = ALPHABET[rng.gen_range(ALPHABET.len())];
            if s.len() + ch.len_utf8() > max_bytes {
                break;
            }
            s.push(ch);
        }
        if require_non_empty_trim && s.trim().is_empty() {
            s = "h".to_string();
        }
        if rng.gen_bool() && s.len() + 4 <= max_bytes && s.chars().count() + 4 <= max_chars {
            s = format!("  {s}  ");
        }
        s
    }

    fn gen_usize_bound(rng: &mut XorShift64, max: usize) -> usize {
        match rng.gen_range(5) {
            0 => 0,
            1 => 1,
            2 => max.saturating_sub(1),
            3 => max,
            _ => rng.gen_range(max + 1),
        }
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-hc-commute-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("config.toml");

    const SEED: u64 = 0xD04A_7C0F_1690_A5E5;
    const SEQUENCES: usize = 256;
    let mut rng = XorShift64(SEED);

    let base_cfg = Config {
        shell: Some("/bin/sh".to_string()),
        ..Default::default()
    };
    let mut optimistic = RemoteHostConfig::from_config(&base_cfg, None);
    let mut disk_cfg = base_cfg;

    let mut seen_variants: u16 = 0;
    let mut seen_families: u8 = 0;
    let mut seen_agent_policies: u8 = 0;
    let mut seen_task_policies: u8 = 0;
    let mut seen_shell_none = false;
    let mut seen_shell_whitespace = false;
    let mut seen_shell_some = false;
    let mut seen_ssh_empty = false;
    let mut seen_ssh_non_empty = false;

    for seq_idx in 0..SEQUENCES {
        let batch_len = 1 + rng.gen_range(6);
        let mut raw_batch = Vec::with_capacity(batch_len);
        for _ in 0..batch_len {
            let kind = rng.gen_range(12);
            seen_variants |= 1u16 << kind;
            let patch = match kind {
                0 => match rng.gen_range(5) {
                    0 => {
                        seen_shell_none = true;
                        RemoteHostConfigPatch::Shell(None)
                    }
                    1 => {
                        seen_shell_whitespace = true;
                        RemoteHostConfigPatch::Shell(Some("   ".to_string()))
                    }
                    2 => {
                        seen_shell_some = true;
                        RemoteHostConfigPatch::Shell(Some(format!(
                            "  {}  ",
                            "a".repeat(MAX_REMOTE_SHELL_PATH_BYTES)
                        )))
                    }
                    _ => {
                        let s = gen_printable_string(
                            &mut rng,
                            MAX_REMOTE_SHELL_PATH_BYTES,
                            MAX_REMOTE_SHELL_PATH_BYTES,
                            true,
                        );
                        seen_shell_some = true;
                        RemoteHostConfigPatch::Shell(Some(s))
                    }
                },
                1 => RemoteHostConfigPatch::ScrollbackMaxBytes(gen_usize_bound(
                    &mut rng,
                    MAX_SCROLLBACK_MAX_BYTES,
                )),
                2 => RemoteHostConfigPatch::HistoryEnabled(rng.gen_bool()),
                3 => RemoteHostConfigPatch::HistoryEncryptScrollback(rng.gen_bool()),
                4 => RemoteHostConfigPatch::HistoryScreenMaxLines(gen_usize_bound(
                    &mut rng,
                    MAX_HISTORY_SCREEN_MAX_LINES,
                )),
                5 => RemoteHostConfigPatch::HistoryShellMaxEntries(gen_usize_bound(
                    &mut rng,
                    MAX_HISTORY_SHELL_MAX_ENTRIES,
                )),
                6 => {
                    let idx = rng.gen_range(NotificationPolicy::ALL.len());
                    seen_agent_policies |= 1u8 << idx;
                    RemoteHostConfigPatch::AgentNotificationPolicy(NotificationPolicy::ALL[idx])
                }
                7 => {
                    let idx = rng.gen_range(NotificationPolicy::ALL.len());
                    seen_task_policies |= 1u8 << idx;
                    RemoteHostConfigPatch::TaskNotificationPolicy(NotificationPolicy::ALL[idx])
                }
                8 => RemoteHostConfigPatch::IncludePromptSummary(rng.gen_bool()),
                9 => RemoteHostConfigPatch::TaskDetectionEnabled(rng.gen_bool()),
                10 => {
                    let idx = rng.gen_range(TaskFamily::ALL.len());
                    seen_families |= 1u8 << idx;
                    RemoteHostConfigPatch::TaskFamilyEnabled {
                        family: TaskFamily::ALL[idx],
                        enabled: rng.gen_bool(),
                    }
                }
                11 => {
                    let count = match rng.gen_range(8) {
                        0 => 0,
                        1 => 1,
                        _ => 2 + rng.gen_range(5),
                    };
                    if count == 0 {
                        seen_ssh_empty = true;
                    } else {
                        seen_ssh_non_empty = true;
                    }
                    let mut hosts = Vec::with_capacity(count);
                    for _ in 0..count {
                        hosts.push(SshHostConfig {
                            title: gen_printable_string(
                                &mut rng,
                                MAX_SSH_HOST_TITLE_CHARS * 4,
                                MAX_SSH_HOST_TITLE_CHARS,
                                true,
                            ),
                            command: gen_printable_string(
                                &mut rng,
                                MAX_SSH_HOST_COMMAND_BYTES,
                                MAX_SSH_HOST_COMMAND_BYTES,
                                true,
                            ),
                        });
                    }
                    RemoteHostConfigPatch::SshHosts(hosts)
                }
                _ => unreachable!(),
            };
            raw_batch.push(patch);
        }

        let validated_batch = RemoteHostConfigPatch::validate_batch(raw_batch.clone())
            .unwrap_or_else(|err| {
                panic!("seed={SEED:#x} seq={seq_idx}: unexpected validation error {err:?} for {raw_batch:?}")
            });
        let mut cfg_patches = Vec::with_capacity(validated_batch.len());
        for validated in validated_batch {
            optimistic.apply_patch(&validated);
            cfg_patches.push(validated.into_config_patch());
        }
        update_config_in_place_batch(&cfg_path, &disk_cfg, &cfg_patches).unwrap();
        let (reloaded, warnings) = load_config_lenient(&cfg_path);
        assert!(
            warnings.is_empty(),
            "seed={SEED:#x} seq={seq_idx}: unexpected warnings {warnings:?} for {raw_batch:?}"
        );
        disk_cfg = reloaded;
        assert_eq!(
            optimistic,
            RemoteHostConfig::from_config(&disk_cfg, None),
            "seed={SEED:#x} seq={seq_idx}: optimistic apply must commute with TOML persist + reload for {raw_batch:?}"
        );
    }

    assert_eq!(seen_variants, (1u16 << 12) - 1, "all 12 patch variants must be covered");
    assert_eq!(
        seen_families,
        (1u8 << TaskFamily::ALL.len()) - 1,
        "all 5 TaskFamily variants must be covered"
    );
    assert_eq!(
        seen_agent_policies,
        (1u8 << NotificationPolicy::ALL.len()) - 1,
        "all agent NotificationPolicy variants must be covered"
    );
    assert_eq!(
        seen_task_policies,
        (1u8 << NotificationPolicy::ALL.len()) - 1,
        "all task NotificationPolicy variants must be covered"
    );
    assert!(seen_shell_none && seen_shell_whitespace && seen_shell_some);
    assert!(seen_ssh_empty && seen_ssh_non_empty);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
