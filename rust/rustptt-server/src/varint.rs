//! Mumble's variable-length integer encoding used in legacy (1.2) UDP voice packets.
//! This is not the protobuf varint: the prefix bits of the first byte give the length.

/// Decodes a varint from the start of `buf`; returns (value, bytes consumed).
pub fn decode(buf: &[u8]) -> Option<(u64, usize)> {
    let b0 = u64::from(*buf.first()?);
    let take = |n: usize| -> Option<u64> {
        let bytes = buf.get(1..1 + n)?;
        Some(bytes.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
    };
    if b0 & 0x80 == 0 {
        Some((b0 & 0x7F, 1))
    } else if b0 & 0xC0 == 0x80 {
        Some(((b0 & 0x3F) << 8 | take(1)?, 2))
    } else if b0 & 0xF0 == 0xF0 {
        match b0 & 0xFC {
            0xF0 => Some((take(4)?, 5)),
            0xF4 => Some((take(8)?, 9)),
            0xF8 => {
                let (v, n) = decode(&buf[1..])?;
                Some((!v, n + 1))
            }
            _ => Some((!(b0 & 0x03), 1)),
        }
    } else if b0 & 0xE0 == 0xE0 {
        Some(((b0 & 0x0F) << 24 | take(3)?, 4))
    } else {
        // 0xC0 prefix
        Some(((b0 & 0x1F) << 16 | take(2)?, 3))
    }
}

/// Appends the varint encoding of `v` to `out` (non-negative values only, which is all the
/// server writes: sessions, sequence numbers and payload headers).
pub fn encode(v: u64, out: &mut Vec<u8>) {
    if v < 0x80 {
        out.push(v as u8);
    } else if v < 0x4000 {
        out.extend_from_slice(&[(v >> 8) as u8 | 0x80, v as u8]);
    } else if v < 0x20_0000 {
        out.extend_from_slice(&[(v >> 16) as u8 | 0xC0, (v >> 8) as u8, v as u8]);
    } else if v < 0x1000_0000 {
        out.extend_from_slice(&[(v >> 24) as u8 | 0xE0, (v >> 16) as u8, (v >> 8) as u8, v as u8]);
    } else if v < 0x1_0000_0000 {
        out.push(0xF0);
        out.extend_from_slice(&(v as u32).to_be_bytes());
    } else {
        out.push(0xF4);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_boundaries() {
        for v in [
            0u64, 1, 0x7F, 0x80, 0x3FFF, 0x4000, 0x1F_FFFF, 0x20_0000, 0xFFF_FFFF, 0x1000_0000,
            0xFFFF_FFFF, 0x1_0000_0000, u64::MAX >> 1,
        ] {
            let mut buf = Vec::new();
            encode(v, &mut buf);
            assert_eq!(decode(&buf), Some((v, buf.len())), "value {v:#x}");
        }
    }

    #[test]
    fn known_encodings() {
        let mut b = Vec::new();
        encode(0x2000 | 50, &mut b); // Opus terminator + 50 bytes
        assert_eq!(b, [0xA0, 0x32]);
        assert_eq!(decode(&[0xFC]), Some((!0u64, 1))); // -1
        assert_eq!(decode(&[0x80]), None); // truncated
    }
}
