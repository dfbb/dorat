//! Pure MQTT 5.0 packet codec and wire-framing helpers.
//!
//! Contains zero domain, crypto, or TLS dependencies.

use tokio::io::{AsyncRead, AsyncReadExt};

/// Maximum permitted inbound MQTT packet Remaining Length (64 KiB).
pub const MAX_INBOUND_PACKET_BYTES: usize = 64 * 1024;

/// Packet type nibble values (high 4 bits of the MQTT fixed header byte).
pub const PKT_CONNECT: u8 = 1;
pub const PKT_CONNACK: u8 = 2;
pub const PKT_PUBLISH: u8 = 3;
pub const PKT_PUBACK: u8 = 4;
pub const PKT_SUBSCRIBE: u8 = 8;
pub const PKT_SUBACK: u8 = 9;
pub const PKT_PINGREQ: u8 = 12;
pub const PKT_PINGRESP: u8 = 13;
pub const PKT_DISCONNECT: u8 = 14;

/// Fixed 2-byte MQTT 5.0 `PINGREQ` packet.
pub const PINGREQ_PACKET: [u8; 2] = [0xc0, 0x00];

/// Fixed 2-byte MQTT 5.0 `DISCONNECT` packet.
pub const DISCONNECT_PACKET: [u8; 2] = [0xe0, 0x00];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MqttCodecError {
    /// String exceeded MQTT's 65535-byte UTF-8 length prefix.
    StringTooLong,
}

impl std::fmt::Display for MqttCodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StringTooLong => f.write_str("MQTT string exceeds 65535 bytes"),
        }
    }
}

impl std::error::Error for MqttCodecError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MqttReadError {
    Io(String),
    MalformedRemainingLength,
    PacketTooLarge(usize),
}

pub fn encode_varint(mut val: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

pub fn decode_varint(buf: &[u8], off: usize) -> Option<(usize, usize)> {
    let mut multiplier: usize = 1;
    let mut val: usize = 0;
    let mut idx = off;
    for _ in 0..4 {
        let b = *buf.get(idx)?;
        idx += 1;
        val += usize::from(b & 0x7f) * multiplier;
        if (b & 0x80) == 0 {
            return Some((val, idx));
        }
        multiplier *= 128;
    }
    None
}

fn encode_str(s: &str, out: &mut Vec<u8>) -> Result<(), MqttCodecError> {
    let bytes = s.as_bytes();
    let len = u16::try_from(bytes.len()).map_err(|_| MqttCodecError::StringTooLong)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

pub fn encode_connect(client_id: &str, keepalive_secs: u16) -> Result<Vec<u8>, MqttCodecError> {
    let mut body = Vec::with_capacity(32 + client_id.len());
    encode_str("MQTT", &mut body)?;
    body.push(5); // Protocol Level 5 (MQTT 5.0)
    body.push(0x02); // Clean Start = 1
    body.extend_from_slice(&keepalive_secs.to_be_bytes());
    body.push(0); // Properties Length = 0
    encode_str(client_id, &mut body)?;

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push(PKT_CONNECT << 4);
    encode_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

pub fn encode_subscribe(topic_filter: &str, packet_id: u16) -> Result<Vec<u8>, MqttCodecError> {
    let mut body = Vec::with_capacity(8 + topic_filter.len());
    body.extend_from_slice(&packet_id.to_be_bytes());
    body.push(0); // Properties Length = 0
    encode_str(topic_filter, &mut body)?;
    body.push(0x00); // QoS 0

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push((PKT_SUBSCRIBE << 4) | 0x02);
    encode_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

pub fn encode_publish_qos0_retained(
    topic: &str,
    payload: &[u8],
    expiry_secs: u32,
) -> Result<Vec<u8>, MqttCodecError> {
    let mut body = Vec::with_capacity(14 + topic.len() + payload.len());
    encode_str(topic, &mut body)?;
    // MQTT 5.0 Properties: 0x02 = Message Expiry Interval (u32 BE)
    body.push(5);
    body.push(0x02);
    body.extend_from_slice(&expiry_secs.to_be_bytes());
    body.extend_from_slice(payload);

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    // PUBLISH (0x30) | QoS 0 | RETAIN (0x01) = 0x31
    pkt.push((PKT_PUBLISH << 4) | 0x01);
    encode_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

pub fn encode_publish_qos1_retained(
    topic: &str,
    payload: &[u8],
    packet_id: u16,
    expiry_secs: u32,
) -> Result<Vec<u8>, MqttCodecError> {
    let mut body = Vec::with_capacity(16 + topic.len() + payload.len());
    encode_str(topic, &mut body)?;
    body.extend_from_slice(&packet_id.to_be_bytes());
    // MQTT 5.0 Properties: 0x02 = Message Expiry Interval (u32 BE)
    body.push(5);
    body.push(0x02);
    body.extend_from_slice(&expiry_secs.to_be_bytes());
    body.extend_from_slice(payload);

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    // PUBLISH (0x30) | QoS 1 (0x02) | RETAIN (0x01) = 0x33
    pkt.push((PKT_PUBLISH << 4) | 0x03);
    encode_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

pub fn decode_connack(head: u8, body: &[u8]) -> Result<(), String> {
    if (head >> 4) != PKT_CONNACK || body.len() < 2 {
        return Err(format!(
            "MQTT expected CONNACK, got packet type {}",
            head >> 4
        ));
    }
    let rc = body[1];
    if rc != 0 {
        return Err(format!("MQTT CONNACK rejected (reason code 0x{rc:02x})"));
    }
    Ok(())
}

pub fn decode_suback(head: u8, body: &[u8]) -> Result<(), String> {
    if (head >> 4) != PKT_SUBACK || body.len() < 4 {
        return Err("MQTT responder SUBACK malformed".to_string());
    }
    let Some((props_len, next)) = decode_varint(body, 2) else {
        return Err("MQTT responder SUBACK properties malformed".to_string());
    };
    let rc = body.get(next + props_len).copied().unwrap_or(0x80);
    if rc >= 0x80 {
        return Err(format!("MQTT responder SUBSCRIBE rejected (0x{rc:02x})"));
    }
    Ok(())
}

pub fn decode_puback(head: u8, body: &[u8], expected_packet_id: u16) -> Result<(), String> {
    if (head >> 4) != PKT_PUBACK || body.len() < 2 {
        return Err(format!(
            "MQTT expected PUBACK, got packet type {}",
            head >> 4
        ));
    }
    let ack_id = u16::from_be_bytes([body[0], body[1]]);
    if ack_id != expected_packet_id {
        return Err(format!(
            "MQTT PUBACK packet id mismatch ({ack_id} != {expected_packet_id})"
        ));
    }
    // In MQTT 5.0, omitted reason code implies 0x00 (Success); 0x10 is "No matching subscribers".
    let rc = body.get(2).copied().unwrap_or(0x00);
    if rc >= 0x80 {
        return Err(format!("MQTT PUBACK rejected (reason code 0x{rc:02x})"));
    }
    Ok(())
}

pub async fn read_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u8, Vec<u8>), MqttReadError> {
    let mut head = [0u8; 1];
    reader
        .read_exact(&mut head)
        .await
        .map_err(|e| MqttReadError::Io(format!("MQTT read header failed: {e}")))?;
    let mut remaining_len: usize = 0;
    let mut multiplier: usize = 1;
    for i in 0..4 {
        let mut b = [0u8; 1];
        reader
            .read_exact(&mut b)
            .await
            .map_err(|e| MqttReadError::Io(format!("MQTT read remaining length failed: {e}")))?;
        remaining_len += usize::from(b[0] & 0x7f) * multiplier;
        if (b[0] & 0x80) == 0 {
            break;
        }
        if i == 3 {
            return Err(MqttReadError::MalformedRemainingLength);
        }
        multiplier *= 128;
    }
    if remaining_len > MAX_INBOUND_PACKET_BYTES {
        return Err(MqttReadError::PacketTooLarge(remaining_len));
    }
    let mut body = vec![0u8; remaining_len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| MqttReadError::Io(format!("MQTT read body failed: {e}")))?;
    Ok((head[0], body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_connect_byte_fixture() {
        let pkt = encode_connect("dorat-test01", 60).unwrap();
        let expected: Vec<u8> = vec![
            0x10, // CONNECT
            25,   // Remaining Length: 6 (MQTT) + 1 (ver) + 1 (flags) + 2 (ka) + 1 (props) + 14 (id)
            0x00, 0x04, b'M', b'Q', b'T', b'T', // Protocol Name
            0x05, // Protocol Level 5
            0x02, // Clean Start
            0x00, 0x3c, // Keep Alive = 60s
            0x00, // Properties Length = 0
            0x00, 0x0c, b'd', b'o', b'r', b'a', b't', b'-', b't', b'e', b's', b't', b'0', b'1',
        ];
        assert_eq!(pkt, expected);
    }

    #[test]
    fn test_subscribe_byte_fixture() {
        let pkt = encode_subscribe("dorat/fixed-url/abc/req", 1).unwrap();
        let mut expected: Vec<u8> = vec![
            0x82, // SUBSCRIBE (QoS 1 required)
            29,   // Remaining Length: 2 (pkt_id) + 1 (props) + 2 (tlen) + 23 (topic) + 1 (qos)
            0x00, 0x01, // Packet Identifier = 1
            0x00, // Properties Length = 0
            0x00, 23, // Topic length
        ];
        expected.extend_from_slice(b"dorat/fixed-url/abc/req");
        expected.push(0x00); // QoS 0
        assert_eq!(pkt, expected);
    }

    #[test]
    fn test_publish_qos1_retained_byte_fixture() {
        let pkt = encode_publish_qos1_retained("dorat/fixed-url/t", b"{}", 1, 7200).unwrap();
        let mut expected: Vec<u8> = vec![
            0x33, // PUBLISH | QoS 1 | RETAIN
            29,   // Remaining Length: 2 + 17 (topic) + 2 (pkt_id) + 6 (props) + 2 (payload)
            0x00, 17,
        ];
        expected.extend_from_slice(b"dorat/fixed-url/t");
        expected.extend_from_slice(&[0x00, 0x01]); // Packet Identifier = 1
        expected.extend_from_slice(&[0x05, 0x02, 0x00, 0x00, 0x1c, 0x20]); // Expiry = 7200s
        expected.extend_from_slice(b"{}");
        assert_eq!(pkt, expected);
    }

    #[test]
    fn test_publish_qos0_retained_probe_reply_byte_fixture() {
        let pkt = encode_publish_qos0_retained("dorat/fixed-url/t", b"?", 7200).unwrap();
        let mut expected: Vec<u8> = vec![
            0x31, // PUBLISH | QoS 0 | RETAIN
            26,   // Remaining Length: 2 + 17 (topic) + 6 (props) + 1 (payload)
            0x00, 17,
        ];
        expected.extend_from_slice(b"dorat/fixed-url/t");
        expected.extend_from_slice(&[0x05, 0x02, 0x00, 0x00, 0x1c, 0x20]); // Expiry = 7200s
        expected.push(b'?');
        assert_eq!(pkt, expected);
    }

    #[test]
    fn test_varint_and_ack_decoders() {
        let mut buf = Vec::new();
        encode_varint(0, &mut buf);
        assert_eq!(buf, [0x00]);
        assert_eq!(decode_varint(&buf, 0), Some((0, 1)));

        buf.clear();
        encode_varint(128, &mut buf);
        assert_eq!(buf, [0x80, 0x01]);
        assert_eq!(decode_varint(&buf, 0), Some((128, 2)));

        assert_eq!(decode_varint(&[0x80, 0x80, 0x80, 0x80], 0), None);

        assert!(decode_connack(0x20, &[0x00, 0x00, 0x00]).is_ok());
        assert!(decode_connack(0x20, &[0x00, 0x86, 0x00]).is_err());

        assert!(decode_suback(0x90, &[0x00, 0x01, 0x00, 0x00]).is_ok());
        assert!(decode_suback(0x90, &[0x00, 0x01, 0x00, 0x80]).is_err());

        assert!(decode_puback(0x40, &[0x00, 0x01, 0x10, 0x00], 1).is_ok());
        assert!(decode_puback(0x40, &[0x00, 0x01], 1).is_ok());
        assert!(decode_puback(0x40, &[0x00, 0x02, 0x00], 1).is_err());
        assert!(decode_puback(0x40, &[0x00, 0x01, 0x87, 0x00], 1).is_err());
    }

    #[tokio::test]
    async fn test_read_packet_enforces_64k_cap_and_reads_valid_frame() {
        let mut ok_stream = std::io::Cursor::new(vec![0x40, 0x02, 0x00, 0x01]);
        let (head, body) = read_packet(&mut ok_stream).await.unwrap();
        assert_eq!(head, 0x40);
        assert_eq!(body, vec![0x00, 0x01]);

        // Remaining length = 65537 (0x81, 0x80, 0x04) exceeds 64 KiB cap.
        let mut huge_stream = std::io::Cursor::new(vec![0x30, 0x81, 0x80, 0x04]);
        let err = read_packet(&mut huge_stream).await.unwrap_err();
        assert_eq!(err, MqttReadError::PacketTooLarge(65537));
    }
}
