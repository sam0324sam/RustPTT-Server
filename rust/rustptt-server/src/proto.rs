//! Mumble TCP control protocol: generated protobuf types and 6-byte frame header.

use bytes::{BufMut, Bytes, BytesMut};

#[allow(clippy::all, missing_docs)]
pub mod mp {
    include!(concat!(env!("OUT_DIR"), "/mumble_proto.rs"));
}

/// Largest control frame accepted from a client (Mumble's own limit is 8 MiB; the RustPTT
/// client never sends anything close to this).
pub const MAX_FRAME_LEN: usize = 1 << 20;

/// Mumble TCP message type ids (index into the protocol's message list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum MsgType {
    Version = 0,
    UdpTunnel = 1,
    Authenticate = 2,
    Ping = 3,
    Reject = 4,
    ServerSync = 5,
    ChannelRemove = 6,
    ChannelState = 7,
    UserRemove = 8,
    UserState = 9,
    BanList = 10,
    TextMessage = 11,
    PermissionDenied = 12,
    Acl = 13,
    QueryUsers = 14,
    CryptSetup = 15,
    ContextActionModify = 16,
    ContextAction = 17,
    UserList = 18,
    VoiceTarget = 19,
    PermissionQuery = 20,
    CodecVersion = 21,
    UserStats = 22,
    RequestBlob = 23,
    ServerConfig = 24,
    SuggestConfig = 25,
    PluginDataTransmission = 26,
    /// RustPTT extension: location subscription and updates.
    RustpttLocation = 100,
    /// RustPTT extension: APK update (OTA).
    RustpttOta = 101,
    /// RustPTT extension: log upload.
    RustpttLog = 102,
    /// RustPTT extension: floor control (who may talk in a channel).
    RustpttFloor = 103,
}

impl MsgType {
    pub fn from_u16(v: u16) -> Option<Self> {
        use MsgType::*;
        Some(match v {
            0 => Version,
            1 => UdpTunnel,
            2 => Authenticate,
            3 => Ping,
            4 => Reject,
            5 => ServerSync,
            6 => ChannelRemove,
            7 => ChannelState,
            8 => UserRemove,
            9 => UserState,
            10 => BanList,
            11 => TextMessage,
            12 => PermissionDenied,
            13 => Acl,
            14 => QueryUsers,
            15 => CryptSetup,
            16 => ContextActionModify,
            17 => ContextAction,
            18 => UserList,
            19 => VoiceTarget,
            20 => PermissionQuery,
            21 => CodecVersion,
            22 => UserStats,
            23 => RequestBlob,
            24 => ServerConfig,
            25 => SuggestConfig,
            26 => PluginDataTransmission,
            100 => RustpttLocation,
            101 => RustpttOta,
            102 => RustpttLog,
            103 => RustpttFloor,
            _ => return None,
        })
    }
}

/// Encodes a protobuf message into a complete control frame.
pub fn frame<M: prost::Message>(ty: MsgType, msg: &M) -> Bytes {
    let len = msg.encoded_len();
    let mut buf = BytesMut::with_capacity(6 + len);
    buf.put_u16(ty as u16);
    buf.put_u32(len as u32);
    msg.encode(&mut buf).expect("BytesMut grows on demand");
    buf.freeze()
}

/// Wraps a raw (unencrypted, legacy-format) voice packet into a UDPTunnel frame.
pub fn tunnel_frame(packet: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(6 + packet.len());
    buf.put_u16(MsgType::UdpTunnel as u16);
    buf.put_u32(packet.len() as u32);
    buf.put_slice(packet);
    buf.freeze()
}

/// Mumble's legacy (1.2) version encoding: major << 16 | minor << 8 | patch.
pub const fn version_v1(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 16) | (minor << 8) | patch
}

/// Permission bits (Mumble ChanACL::Perm).
pub mod perm {
    pub const WRITE: u32 = 0x1;
    pub const TRAVERSE: u32 = 0x2;
    pub const ENTER: u32 = 0x4;
    pub const SPEAK: u32 = 0x8;
    pub const MUTE_DEAFEN: u32 = 0x10;
    pub const MOVE: u32 = 0x20;
    pub const MAKE_CHANNEL: u32 = 0x40;
    pub const WHISPER: u32 = 0x100;
    pub const TEXT_MESSAGE: u32 = 0x200;

    /// What every connected user may do in every channel.
    pub const USER: u32 = TRAVERSE | ENTER | SPEAK | WHISPER | TEXT_MESSAGE;
    /// SuperUser: everything this server implements.
    pub const ADMIN: u32 = USER | WRITE | MUTE_DEAFEN | MOVE | MAKE_CHANNEL;
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn rustptt_location_type_id_is_100() {
        assert_eq!(MsgType::from_u16(100), Some(MsgType::RustpttLocation));
        let f = frame(MsgType::RustpttLocation, &mp::RustpttLocation {
            kind: Some(mp::rustptt_location::Kind::LocateNow as i32), ..Default::default() });
        assert_eq!(u16::from_be_bytes([f[0], f[1]]), 100);
        assert_eq!(mp::rustptt_location::Kind::Unspecified as i32, 0);
        assert_eq!(mp::rustptt_location::Kind::ReportNow as i32, 6);
        let p = mp::Ping { rustptt_fix_ack: Some(7), rustptt_fixes: vec![mp::RustpttFix { seq: Some(7), ..Default::default() }], ..Default::default() };
        let back = mp::Ping::decode(p.encode_to_vec().as_slice()).unwrap();
        assert_eq!((back.rustptt_fix_ack, back.rustptt_fixes[0].seq), (Some(7), Some(7)));
    }

    #[test]
    fn rustptt_ota_and_log_type_ids() {
        assert_eq!(MsgType::from_u16(101), Some(MsgType::RustpttOta));
        assert_eq!(MsgType::from_u16(102), Some(MsgType::RustpttLog));
        assert_eq!(MsgType::from_u16(103), Some(MsgType::RustpttFloor));
        assert_eq!(MsgType::from_u16(104), None);
        let f = frame(MsgType::RustpttOta, &mp::RustpttOta::default());
        assert_eq!(u16::from_be_bytes([f[0], f[1]]), 101);
        let f = frame(MsgType::RustpttLog, &mp::RustpttLog::default());
        assert_eq!(u16::from_be_bytes([f[0], f[1]]), 102);
        assert_eq!(mp::rustptt_ota::Kind::Unspecified as i32, 0);
        assert_eq!(mp::rustptt_log::Kind::Unspecified as i32, 0);
        assert_eq!(mp::rustptt_ota::Kind::Error as i32, 5);
        assert_eq!(mp::rustptt_log::Kind::Ack as i32, 3);
    }

    #[test]
    fn rustptt_ota_data_round_trips() {
        let m = mp::RustpttOta {
            kind: Some(mp::rustptt_ota::Kind::Data as i32),
            sha256: Some("ab".repeat(32)),
            offset: Some(262_144),
            data: Some(vec![7u8; 256 * 1024]),
            ..Default::default()
        };
        let back = mp::RustpttOta::decode(m.encode_to_vec().as_slice()).unwrap();
        assert_eq!(back, m);
        let l = mp::RustpttLog {
            kind: Some(mp::rustptt_log::Kind::Upload as i32),
            reason: Some("crash".into()),
            data: Some(vec![1, 2, 3]),
            request_id: Some("0123456789abcdef".into()),
            ..Default::default()
        };
        assert_eq!(mp::RustpttLog::decode(l.encode_to_vec().as_slice()).unwrap(), l);
    }

    #[test]
    fn rustptt_floor_type_id_and_round_trip() {
        use mp::rustptt_floor::Kind;
        assert_eq!(MsgType::from_u16(103), Some(MsgType::RustpttFloor));
        let m = mp::RustpttFloor {
            kind: Some(Kind::Denied as i32),
            request_id: Some(0xFFFF_FFFF),
            session: Some(42),
            channel_id: Some(3),
            reason: Some("busy".into()),
            seq: Some(0xFFFF_FFFF),
        };
        let f = frame(MsgType::RustpttFloor, &m);
        assert_eq!(u16::from_be_bytes([f[0], f[1]]), 103);
        assert_eq!(u32::from_be_bytes([f[2], f[3], f[4], f[5]]) as usize, f.len() - 6);
        assert_eq!(mp::RustpttFloor::decode(&f[6..]).unwrap(), m);
        let kinds = [Kind::Unspecified, Kind::Request, Kind::Granted, Kind::Denied, Kind::Release, Kind::Taken, Kind::Idle, Kind::Revoked];
        for (i, k) in kinds.into_iter().enumerate() {
            assert_eq!(k as i32, i as i32);
        }
        // An empty message decodes to all-unset fields (kind unspecified).
        assert_eq!(mp::RustpttFloor::decode(&[][..]).unwrap().kind(), Kind::Unspecified);
    }
}
