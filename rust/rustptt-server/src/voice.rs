//! Legacy (Mumble 1.2) UDP packet format.
//!
//! Client → server: `[type<<5 | target][varint seq][varint opus_hdr][opus...][positional?]`
//! Server → client: `[type<<5 | context][varint sender_session][varint seq][varint opus_hdr]...`
//! where `opus_hdr = len | 0x2000 if this is the utterance's last packet`.

use crate::varint;

pub const TYPE_CELT_ALPHA: u8 = 0;
pub const TYPE_PING: u8 = 1;
pub const TYPE_SPEEX: u8 = 2;
pub const TYPE_CELT_BETA: u8 = 3;
pub const TYPE_OPUS: u8 = 4;
/// RustPTT floor control: the header byte is `TYPE_FLOOR << 5` (low 5 bits 0), followed by the
/// RustpttFloor protobuf bytes, exactly the body of a TCP type-103 message. Both directions,
/// inside the per-client UDP crypto like voice and ping.
pub const TYPE_FLOOR: u8 = 5;

/// Target used by clients for normal talking (to the current channel).
pub const TARGET_NORMAL: u8 = 0;
/// Server loopback (echo own voice back).
pub const TARGET_LOOPBACK: u8 = 31;

pub const OPUS_TERMINATOR: u64 = 0x2000;
pub const OPUS_LEN_MASK: u64 = 0x1FFF;

pub fn packet_type(packet: &[u8]) -> Option<u8> {
    packet.first().map(|b| b >> 5)
}

pub fn target(packet: &[u8]) -> Option<u8> {
    packet.first().map(|b| b & 0x1F)
}

/// Parsed client Opus packet (borrowing the payload).
#[derive(Debug, PartialEq, Eq)]
pub struct OpusPacket<'a> {
    pub target: u8,
    pub seq: u64,
    pub terminator: bool,
    pub opus: &'a [u8],
    /// Anything after the Opus payload (positional audio), forwarded untouched.
    pub trailer: &'a [u8],
}

pub fn parse_opus(packet: &[u8]) -> Option<OpusPacket<'_>> {
    if packet_type(packet)? != TYPE_OPUS {
        return None;
    }
    let mut pos = 1;
    let (seq, n) = varint::decode(&packet[pos..])?;
    pos += n;
    let (hdr, n) = varint::decode(&packet[pos..])?;
    pos += n;
    let len = (hdr & OPUS_LEN_MASK) as usize;
    let opus = packet.get(pos..pos + len)?;
    Some(OpusPacket {
        target: target(packet)?,
        seq,
        terminator: hdr & OPUS_TERMINATOR != 0,
        opus,
        trailer: &packet[pos + len..],
    })
}

/// Builds the packet sent to receivers: header byte with the outgoing context, the sender's
/// session, then the client's packet body (everything after its header byte) unchanged.
pub fn relay(packet: &[u8], context: u8, sender_session: u32) -> Vec<u8> {
    let ty = packet[0] >> 5;
    let mut out = Vec::with_capacity(packet.len() + 5);
    out.push((ty << 5) | (context & 0x1F));
    varint::encode(u64::from(sender_session), &mut out);
    out.extend_from_slice(&packet[1..]);
    out
}

/// Builds a client-format Opus packet (used by tests and, later, by the denoiser).
pub fn build_opus(target: u8, seq: u64, opus: &[u8], terminator: bool) -> Vec<u8> {
    let mut out = vec![(TYPE_OPUS << 5) | (target & 0x1F)];
    varint::encode(seq, &mut out);
    let hdr = opus.len() as u64 | if terminator { OPUS_TERMINATOR } else { 0 };
    varint::encode(hdr, &mut out);
    out.extend_from_slice(opus);
    out
}

/// The client packet `p` with its Opus payload replaced (denoised); target, sequence number,
/// terminator flag and positional trailer are kept.
pub fn replace_opus(p: &OpusPacket<'_>, opus: &[u8]) -> Vec<u8> {
    let mut out = build_opus(p.target, p.seq, opus, p.terminator);
    out.extend_from_slice(p.trailer);
    out
}

/// Legacy unencrypted server-info ping (used by server lists and the Docker healthcheck):
/// 12-byte request `[0u32][ident u64]`, 24-byte reply
/// `[version u32][ident u64][users u32][max_users u32][bandwidth u32]`, all big-endian.
pub fn info_ping_reply(req: &[u8], version: u32, users: u32, max_users: u32, bandwidth: u32) -> Option<[u8; 24]> {
    if req.len() != 12 || req[..4] != [0, 0, 0, 0] {
        return None;
    }
    let mut out = [0u8; 24];
    out[..4].copy_from_slice(&version.to_be_bytes());
    out[4..12].copy_from_slice(&req[4..12]);
    out[12..16].copy_from_slice(&users.to_be_bytes());
    out[16..20].copy_from_slice(&max_users.to_be_bytes());
    out[20..24].copy_from_slice(&bandwidth.to_be_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_roundtrip_and_relay() {
        let pkt = build_opus(0, 1234, &[1, 2, 3, 4, 5], true);
        let p = parse_opus(&pkt).unwrap();
        assert_eq!((p.target, p.seq, p.terminator, p.opus), (0, 1234, true, &[1u8, 2, 3, 4, 5][..]));

        let out = relay(&pkt, 0, 300);
        assert_eq!(out[0], TYPE_OPUS << 5);
        let (session, n) = varint::decode(&out[1..]).unwrap();
        assert_eq!(session, 300);
        assert_eq!(&out[1 + n..], &pkt[1..]);
    }

    #[test]
    fn empty_terminator_packet_parses() {
        let pkt = build_opus(0, 7, &[], true);
        let p = parse_opus(&pkt).unwrap();
        assert!(p.terminator);
        assert!(p.opus.is_empty());
    }

    #[test]
    fn replace_opus_keeps_header_flags_and_trailer() {
        let mut pkt = build_opus(0, 300, &[9; 20], true);
        pkt.extend_from_slice(&[7, 7, 7]); // positional trailer
        let p = parse_opus(&pkt).unwrap();
        let out = replace_opus(&p, &[1, 2, 3]);
        let q = parse_opus(&out).unwrap();
        assert_eq!((q.target, q.seq, q.terminator), (0, 300, true));
        assert_eq!((q.opus, q.trailer), (&[1u8, 2, 3][..], &[7u8, 7, 7][..]));
    }

    #[test]
    fn truncated_packet_rejected() {
        let mut pkt = build_opus(0, 7, &[9; 20], false);
        pkt.truncate(pkt.len() - 1);
        assert!(parse_opus(&pkt).is_none());
    }

    #[test]
    fn info_ping() {
        let mut req = [0u8; 12];
        req[4..].copy_from_slice(&42u64.to_be_bytes());
        let r = info_ping_reply(&req, 0x010205, 3, 100, 72000).unwrap();
        assert_eq!(&r[4..12], &42u64.to_be_bytes());
        assert_eq!(u32::from_be_bytes(r[12..16].try_into().unwrap()), 3);
        assert!(info_ping_reply(&[1; 12], 0, 0, 0, 0).is_none());
    }

    #[test]
    fn parse_opus_rejects_a_megabyte_of_negation_prefixes() {
        let mut p = vec![0x80u8]; // type Opus, target 0
        p.extend(std::iter::repeat_n(0xF8, 1 << 20));
        assert!(parse_opus(&p).is_none());
    }
}
