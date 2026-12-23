//! Mode 2 session contract over coordination-tunnel `data` frames, shared by the joiner and the origin.
//!
//! Every Mode 2 session runs on its own random `session_id` (see [`new_session_id`]); its first frame
//! fixes its mode for good, per [`classify_first_frame`]:
//! - **IK** (first byte `0x00`, the high byte of IK msg1's 2-byte length prefix): frames carry the raw
//!   `akort_mesh::noise` byte stream, chunked arbitrarily, so the receiver reassembles it as a stream.
//! - **Pairing** (first byte [`TAG_PAIR_START_REQUEST`]): each frame is one tag byte followed by exactly
//!   one protobuf (see [`encode_pairing_frame`]). A session carries exactly one
//!   `PairStart`→`PairFinish` exchange; the joiner closes it after [`TAG_PAIR_FINISH_RESPONSE`] or
//!   [`TAG_PAIR_ERROR`].
//! - Anything else is discarded (and acked).
//!
//! **Close:** either side may end a *pairing* session with a close frame, exactly two bytes
//! `[TAG_CLOSE, reason]` (see [`encode_close`]); the receiver tears the session down at once and
//! fails every in-flight call on it with the reason. IK sessions never carry an in-band close
//! (their data is raw Noise with any chunking); they close out of band through the relay's
//! session-close signal, which carries the same one-byte [`CloseReason`].
//!
//! The origin pins each session's mode from its first frame and rejects any later frame that would
//! change it. Error frames carry only an [`ErrorCode`] from a fixed, uniform set that never reveals
//! whether an offer exists.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

pub const TAG_PAIR_START_REQUEST: u8 = 0x01;
pub const TAG_PAIR_START_RESPONSE: u8 = 0x02;
pub const TAG_PAIR_FINISH_REQUEST: u8 = 0x03;
pub const TAG_PAIR_FINISH_RESPONSE: u8 = 0x04;
pub const TAG_PAIR_ERROR: u8 = 0x0F;
/// First byte of IK msg1: the high byte of its 2-byte big-endian length prefix (msg1 < 256 bytes).
pub const FIRST_BYTE_IK: u8 = 0x00;
pub const SESSION_ID_BYTES: usize = 16;
/// Ends a pairing session in band; outside the pairing tags and never a first IK byte.
pub const TAG_CLOSE: u8 = 0x10;

const TUNNEL_PATH: &str = "/v1/tunnel";
const RENDEZVOUS_PATH: &str = "/v1/rendezvous/";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Mode2Error {
    #[error("coordination url must be https://host[:port][/path]")]
    InsecureUrl,
    #[error("rendezvous handle is malformed")]
    Handle,
    #[error("empty pairing frame")]
    Empty,
    #[error("unknown pairing frame tag {0:#04x}")]
    UnknownTag(u8),
    #[error("pairing error frame carries an unknown code")]
    UnknownErrorCode,
    #[error("not a close frame")]
    NotClose,
    #[error("secure random source failed")]
    Rng,
}

/// The only reasons an origin may send in a [`TAG_PAIR_ERROR`] frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    NotFound,
    LockedOut,
    Expired,
    Invalid,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::LockedOut => "locked_out",
            Self::Expired => "expired",
            Self::Invalid => "invalid",
        }
    }

    pub fn parse(code: &[u8]) -> Result<Self, Mode2Error> {
        [
            Self::NotFound,
            Self::LockedOut,
            Self::Expired,
            Self::Invalid,
        ]
        .into_iter()
        .find(|c| c.as_str().as_bytes() == code)
        .ok_or(Mode2Error::UnknownErrorCode)
    }
}

/// Why a session was closed; one byte, both in a pairing close frame and in the relay's
/// out-of-band session-close signal for IK sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Invalid = 1,
    NotFound = 2,
    LockedOut = 3,
    Expired = 4,
    Revoked = 5,
}

impl CloseReason {
    const ALL: [Self; 5] = [
        Self::Invalid,
        Self::NotFound,
        Self::LockedOut,
        Self::Expired,
        Self::Revoked,
    ];
}

pub fn encode_close(reason: CloseReason) -> [u8; 2] {
    [TAG_CLOSE, reason as u8]
}

/// `Ok` only for an exact 2-byte close with a known reason; an unknown reason is still a close,
/// reported as [`CloseReason::Invalid`] so the session always ends.
pub fn decode_close(frame: &[u8]) -> Result<CloseReason, Mode2Error> {
    match frame {
        [TAG_CLOSE, code] => Ok(CloseReason::ALL
            .into_iter()
            .find(|r| *r as u8 == *code)
            .unwrap_or(CloseReason::Invalid)),
        _ => Err(Mode2Error::NotClose),
    }
}

/// What the first frame of an unknown `session_id` opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstFrame {
    Ik,
    Pairing,
    Discard,
}

pub fn classify_first_frame(frame: &[u8]) -> FirstFrame {
    match frame.first() {
        Some(&FIRST_BYTE_IK) => FirstFrame::Ik,
        Some(&TAG_PAIR_START_REQUEST) => FirstFrame::Pairing,
        _ => FirstFrame::Discard,
    }
}

/// One pairing-session frame; the byte slices are encoded protobufs of the named message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingFrame<'a> {
    StartRequest(&'a [u8]),
    StartResponse(&'a [u8]),
    FinishRequest(&'a [u8]),
    FinishResponse(&'a [u8]),
    Error(ErrorCode),
}

pub fn encode_pairing_frame(frame: &PairingFrame<'_>) -> Vec<u8> {
    let (tag, body): (u8, &[u8]) = match frame {
        PairingFrame::StartRequest(b) => (TAG_PAIR_START_REQUEST, b),
        PairingFrame::StartResponse(b) => (TAG_PAIR_START_RESPONSE, b),
        PairingFrame::FinishRequest(b) => (TAG_PAIR_FINISH_REQUEST, b),
        PairingFrame::FinishResponse(b) => (TAG_PAIR_FINISH_RESPONSE, b),
        PairingFrame::Error(code) => (TAG_PAIR_ERROR, code.as_str().as_bytes()),
    };
    let mut out = Vec::with_capacity(1 + body.len());
    out.push(tag);
    out.extend_from_slice(body);
    out
}

pub fn decode_pairing_frame(frame: &[u8]) -> Result<PairingFrame<'_>, Mode2Error> {
    let (&tag, body) = frame.split_first().ok_or(Mode2Error::Empty)?;
    Ok(match tag {
        TAG_PAIR_START_REQUEST => PairingFrame::StartRequest(body),
        TAG_PAIR_START_RESPONSE => PairingFrame::StartResponse(body),
        TAG_PAIR_FINISH_REQUEST => PairingFrame::FinishRequest(body),
        TAG_PAIR_FINISH_RESPONSE => PairingFrame::FinishResponse(body),
        TAG_PAIR_ERROR => PairingFrame::Error(ErrorCode::parse(body)?),
        other => return Err(Mode2Error::UnknownTag(other)),
    })
}

/// `https://host[:port][/base]` with any trailing `/` removed; plaintext or other schemes are refused.
fn coordination_base(coordination_url: &str) -> Result<&str, Mode2Error> {
    let base = coordination_url.trim().trim_end_matches('/');
    let rest = base
        .strip_prefix("https://")
        .ok_or(Mode2Error::InsecureUrl)?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || rest.contains(['?', '#', ' ']) {
        return Err(Mode2Error::InsecureUrl);
    }
    Ok(base)
}

/// `GET` target that takes the one-shot rendezvous offer for `handle`.
pub fn rendezvous_url(coordination_url: &str, handle: &str) -> Result<String, Mode2Error> {
    let valid = (22..=64).contains(&handle.len())
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(Mode2Error::Handle);
    }
    Ok(format!(
        "{}{RENDEZVOUS_PATH}{handle}",
        coordination_base(coordination_url)?
    ))
}

/// `wss://…/v1/tunnel` for the coordination server at `coordination_url`.
pub fn tunnel_url(coordination_url: &str) -> Result<String, Mode2Error> {
    let base = coordination_base(coordination_url)?;
    Ok(format!("wss://{}{TUNNEL_PATH}", &base["https://".len()..]))
}

/// A fresh random `session_id`: 16 bytes, base64url without padding (22 chars).
pub fn new_session_id() -> Result<String, Mode2Error> {
    let mut bytes = [0u8; SESSION_ID_BYTES];
    crate::tls::crypto_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| Mode2Error::Rng)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::noise::{StaticKeypair, initiate};

    #[tokio::test]
    async fn mode2_ik_msg1_first_byte_is_zero_and_classifies_as_ik() {
        let (local, remote) = (
            StaticKeypair::generate().unwrap(),
            StaticKeypair::generate().unwrap(),
        );
        let (a, mut b) = tokio::io::duplex(1024);
        let dial = tokio::spawn(async move { initiate(a, &local, &remote.public).await });
        let mut prefix = [0u8; 2];
        b.read_exact(&mut prefix).await.unwrap();
        assert_eq!(prefix[0], FIRST_BYTE_IK);
        assert!(usize::from(u16::from_be_bytes(prefix)) < 256);
        assert_eq!(classify_first_frame(&prefix), FirstFrame::Ik);
        dial.abort();
    }

    #[test]
    fn mode2_first_frame_classifier_opens_pairing_only_with_pair_start() {
        assert_eq!(
            classify_first_frame(&[TAG_PAIR_START_REQUEST, 9]),
            FirstFrame::Pairing
        );
        for other in [
            &[][..],
            &[TAG_PAIR_START_RESPONSE][..],
            &[TAG_PAIR_FINISH_REQUEST, 1][..],
            &[TAG_PAIR_ERROR][..],
            &[0x7F][..],
        ] {
            assert_eq!(
                classify_first_frame(other),
                FirstFrame::Discard,
                "{other:?}"
            );
        }
    }

    #[test]
    fn mode2_pairing_frames_round_trip_and_reject_unknown_tags_and_codes() {
        let frames = [
            PairingFrame::StartRequest(b"a"),
            PairingFrame::StartResponse(b"bb"),
            PairingFrame::FinishRequest(b""),
            PairingFrame::FinishResponse(b"dddd"),
            PairingFrame::Error(ErrorCode::NotFound),
            PairingFrame::Error(ErrorCode::LockedOut),
            PairingFrame::Error(ErrorCode::Expired),
            PairingFrame::Error(ErrorCode::Invalid),
        ];
        for frame in frames {
            assert_eq!(
                decode_pairing_frame(&encode_pairing_frame(&frame)),
                Ok(frame)
            );
        }
        assert_eq!(
            encode_pairing_frame(&PairingFrame::Error(ErrorCode::NotFound)),
            b"\x0fnot_found"
        );
        assert_eq!(decode_pairing_frame(&[]), Err(Mode2Error::Empty));
        assert_eq!(
            decode_pairing_frame(&[0x05]),
            Err(Mode2Error::UnknownTag(5))
        );
        assert_eq!(
            decode_pairing_frame(b"\x0foffer offer-1 does not exist"),
            Err(Mode2Error::UnknownErrorCode)
        );
    }

    #[test]
    fn mode2_urls_derive_from_https_coordination_url_only() {
        let handle = crate::canon::rendezvous_handle("ABCDEFGH");
        assert_eq!(
            rendezvous_url("https://coord.example:8443/", &handle).unwrap(),
            format!("https://coord.example:8443/v1/rendezvous/{handle}")
        );
        assert_eq!(
            tunnel_url("https://coord.example/base/").unwrap(),
            "wss://coord.example/base/v1/tunnel"
        );
        for bad in [
            "http://coord.example",
            "wss://coord.example",
            "https://",
            "coord.example",
        ] {
            assert_eq!(tunnel_url(bad), Err(Mode2Error::InsecureUrl), "{bad}");
        }
        assert_eq!(
            rendezvous_url("https://coord.example", "../admin"),
            Err(Mode2Error::Handle)
        );
    }

    #[test]
    fn mode2_close_frames_round_trip_and_never_open_a_session() {
        for reason in CloseReason::ALL {
            let frame = encode_close(reason);
            assert_eq!(frame.len(), 2);
            assert_eq!(decode_close(&frame), Ok(reason));
            assert_eq!(classify_first_frame(&frame), FirstFrame::Discard);
            assert_eq!(
                decode_pairing_frame(&frame),
                Err(Mode2Error::UnknownTag(TAG_CLOSE))
            );
        }
        assert_eq!(encode_close(CloseReason::Revoked), [0x10, 5]);
        assert_eq!(decode_close(&[TAG_CLOSE, 0xEE]), Ok(CloseReason::Invalid));
        for not_close in [
            &[][..],
            &[TAG_CLOSE][..],
            &[TAG_CLOSE, 1, 0][..],
            &[TAG_PAIR_ERROR, 1][..],
        ] {
            assert_eq!(decode_close(not_close), Err(Mode2Error::NotClose));
        }
    }

    #[test]
    fn mode2_session_ids_are_16_random_bytes_b64url() {
        let (a, b) = (new_session_id().unwrap(), new_session_id().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 22);
        assert_eq!(URL_SAFE_NO_PAD.decode(&a).unwrap().len(), SESSION_ID_BYTES);
    }
}
