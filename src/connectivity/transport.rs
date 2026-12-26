//! Versioned application-layer encryption for untrusted HTTP transports.
//!
//! HTTP still exposes routing and traffic-shape metadata. This module protects
//! credentials and payload bytes with independent request/response keys.

use aes_gcm::aead::{Aead as _, Generate as _, Payload};
use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce};
use anyhow::{anyhow, Context as _};
use base64::Engine as _;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub const VERSION: u8 = 1;
/// Authenticates envelope metadata as well as the route/payload.
pub const VERSION_V2: u8 = 2;
pub const SUPPORTED_VERSIONS: [u8; 2] = [VERSION, VERSION_V2];
pub const MAX_CLOCK_SKEW_MS: u128 = 5 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub version: u8,
    pub timestamp_ms: u128,
    pub nonce: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone, Copy)]
pub enum Direction {
    Request,
    Response,
    PairingRequest,
    PairingResponse,
}

impl Direction {
    fn info(self) -> &'static [u8] {
        match self {
            Self::Request => b"muqun-transport-v1/request",
            Self::Response => b"muqun-transport-v1/response",
            Self::PairingRequest => b"muqun-transport-v1/pairing-request",
            Self::PairingResponse => b"muqun-transport-v1/pairing-response",
        }
    }
}

pub fn decode_key(value: &str) -> anyhow::Result<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(value))
        .context("invalid transport key encoding")
}

fn derive_key(material: &[u8], direction: Direction) -> anyhow::Result<[u8; 32]> {
    let hkdf = Hkdf::<Sha256>::new(Some(b"muqun-transport-v1"), material);
    let mut key = [0_u8; 32];
    hkdf.expand(direction.info(), &mut key)
        .map_err(|_| anyhow!("failed to derive transport key"))?;
    Ok(key)
}

/// Per-stream key for an encrypted server-sent event stream.
///
/// One whole-response envelope cannot authenticate a stream that never ends,
/// so each event is sealed on its own under a key derived per connection. The
/// info string carries the stream id AND the request envelope's nonce: the
/// nonce binds the stream to the one request that opened it, so a captured
/// stream replayed into a later connection derives a different key and never
/// opens. Must match the app's `sse-record` derivation byte for byte.
pub fn derive_stream_key(
    material: &[u8],
    stream_id: &str,
    request_nonce: &str,
) -> anyhow::Result<[u8; 32]> {
    let hkdf = Hkdf::<Sha256>::new(Some(b"muqun-transport-v1"), material);
    let info = format!("muqun-transport-v1/sse/{stream_id}/{request_nonce}");
    let mut key = [0_u8; 32];
    hkdf.expand(info.as_bytes(), &mut key)
        .map_err(|_| anyhow!("failed to derive stream key"))?;
    Ok(key)
}

/// Server-to-client key for one encrypted WebSocket connection (`GET /api/ws`).
///
/// A sibling of [`derive_stream_key`] rather than a mode of it: the info
/// string names the transport, so an SSE record can never be replayed into a
/// socket (or the reverse) under the same connection id and request nonce.
/// The connection id is minted by the gateway per upgrade; the request nonce
/// is the upgrade request envelope's, which binds the socket to the one
/// authenticated request that opened it.
pub fn derive_ws_server_key(
    material: &[u8],
    connection_id: &str,
    request_nonce: &str,
) -> anyhow::Result<[u8; 32]> {
    derive_info_key(
        material,
        &format!("muqun-transport-v1/ws/{connection_id}/{request_nonce}"),
    )
}

/// Client-to-server key for one encrypted WebSocket connection.
///
/// Per connection, not the device's static `Direction::Request` key: client
/// frames use their sequence number as the AES-GCM nonce, and every connection
/// counts from zero, so a key shared across connections would repeat
/// (key, nonce) pairs -- which in GCM leaks the XOR of the plaintexts and the
/// authentication key. Binding the connection id and request nonce into the
/// info makes every connection's client key unique, exactly as the server
/// direction's is.
pub fn derive_ws_client_key(
    material: &[u8],
    connection_id: &str,
    request_nonce: &str,
) -> anyhow::Result<[u8; 32]> {
    derive_info_key(
        material,
        &format!("muqun-transport-v1/ws-client/{connection_id}/{request_nonce}"),
    )
}

fn derive_info_key(material: &[u8], info: &str) -> anyhow::Result<[u8; 32]> {
    let hkdf = Hkdf::<Sha256>::new(Some(b"muqun-transport-v1"), material);
    let mut key = [0_u8; 32];
    hkdf.expand(info.as_bytes(), &mut key)
        .map_err(|_| anyhow!("failed to derive stream key"))?;
    Ok(key)
}

/// The nonce for one stream event: the sequence number, big-endian, in the low
/// bytes. Unique under the per-stream key by construction, which is what lets
/// the stream skip per-event random nonces and their collision arithmetic.
fn stream_nonce(seq: u64) -> [u8; 12] {
    let mut nonce = [0_u8; 12];
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    nonce
}

/// Seal one server-sent event for an encrypted stream. Returns the base64url
/// ciphertext (tag appended); `seq` is bound through both the nonce and the
/// caller's AAD, so reordering, splicing and replay all fail authentication.
pub fn seal_stream_event(
    key: &[u8; 32],
    seq: u64,
    aad: &[u8],
    plaintext: &[u8],
) -> anyhow::Result<String> {
    let cipher = Aes256Gcm::new_from_slice(key).expect("AES-256 key has fixed length");
    let nonce = stream_nonce(seq);
    let ciphertext = cipher
        .encrypt(
            &Nonce::try_from(nonce.as_slice())?,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow!("stream encryption failed"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ciphertext))
}

/// The inverse of `seal_stream_event`: what a client does to every record, and
/// what the gateway does to every client frame on an encrypted WebSocket.
pub fn open_stream_event(
    key: &[u8; 32],
    seq: u64,
    aad: &[u8],
    ciphertext: &str,
) -> anyhow::Result<Vec<u8>> {
    let sealed = decode_key(ciphertext)?;
    let cipher = Aes256Gcm::new_from_slice(key).expect("AES-256 key has fixed length");
    let nonce = stream_nonce(seq);
    cipher
        .decrypt(
            &Nonce::try_from(nonce.as_slice())?,
            Payload { msg: &sealed, aad },
        )
        .map_err(|_| anyhow!("stream authentication failed"))
}

/// Binary counterpart of [`seal_stream_event`] for high-throughput binary WebSocket
/// streams (such as 60fps H.264 video frames). Prepends the 8-byte big-endian
/// sequence number directly to the AES-256-GCM ciphertext (`24` bytes overhead,
/// zero base64 or JSON allocation).
pub fn seal_stream_bytes(
    key: &[u8; 32],
    seq: u64,
    aad: &[u8],
    plaintext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).expect("AES-256 key has fixed length");
    let nonce = stream_nonce(seq);
    let ciphertext = cipher
        .encrypt(
            &Nonce::try_from(nonce.as_slice())?,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow!("binary stream encryption failed"))?;
    let mut out = Vec::with_capacity(8 + ciphertext.len());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Inverse of [`seal_stream_bytes`]. Enforces exact monotonic sequence matching
/// before attempting AES-256-GCM decryption.
pub fn open_stream_bytes(
    key: &[u8; 32],
    expected_seq: u64,
    aad: &[u8],
    wire: &[u8],
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(wire.len() >= 8 + 16, "sealed binary frame too short");
    let seq = u64::from_be_bytes(wire[..8].try_into().expect("8-byte prefix"));
    anyhow::ensure!(seq == expected_seq, "binary stream frame out of order");
    let cipher = Aes256Gcm::new_from_slice(key).expect("AES-256 key has fixed length");
    let nonce = stream_nonce(seq);
    cipher
        .decrypt(
            &Nonce::try_from(nonce.as_slice())?,
            Payload {
                msg: &wire[8..],
                aad,
            },
        )
        .map_err(|_| anyhow!("binary stream authentication failed"))
}

/// Server-side E2EE frame codec for raw binary WebSocket relays.
///
/// Sends one initial JSON text handshake (`seq = 0`) carrying `cid` so the
/// client can derive per-connection keys, then seals every binary payload with
/// [`seal_stream_bytes`].
pub struct BinaryStreamServerCodec {
    server_key: [u8; 32],
    client_key: [u8; 32],
    connection_id: String,
    request_aad: String,
    send_seq: u64,
    recv_seq: u64,
}

impl BinaryStreamServerCodec {
    pub fn new(
        material: &[u8],
        request_aad: &str,
        request_nonce: &str,
        connection_id: &str,
    ) -> anyhow::Result<(Self, String)> {
        let mut codec = Self {
            server_key: derive_ws_server_key(material, connection_id, request_nonce)?,
            client_key: derive_ws_client_key(material, connection_id, request_nonce)?,
            connection_id: connection_id.to_owned(),
            request_aad: request_aad.to_owned(),
            send_seq: 0,
            recv_seq: 0,
        };
        let aad0 = codec.aad(0);
        let c0 = seal_stream_event(
            &codec.server_key,
            0,
            aad0.as_bytes(),
            br#"{"t":"simfarm_ready"}"#,
        )?;
        codec.send_seq = 1;
        let handshake = serde_json::json!({
            "seq": 0,
            "cid": codec.connection_id,
            "c": c0,
        })
        .to_string();
        Ok((codec, handshake))
    }

    fn aad(&self, seq: u64) -> String {
        format!("{}\n{}\n{}", self.request_aad, self.connection_id, seq)
    }

    pub fn seal_binary(&mut self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        let seq = self.send_seq;
        let aad = self.aad(seq);
        let out = seal_stream_bytes(&self.server_key, seq, aad.as_bytes(), plaintext)?;
        self.send_seq += 1;
        Ok(out)
    }

    pub fn open_binary(&mut self, wire: &[u8]) -> anyhow::Result<Vec<u8>> {
        let seq = self.recv_seq;
        let aad = self.aad(seq);
        let out = open_stream_bytes(&self.client_key, seq, aad.as_bytes(), wire)?;
        self.recv_seq += 1;
        Ok(out)
    }
}

/// Client-side counterpart to [`BinaryStreamServerCodec`].
pub struct BinaryStreamClientCodec {
    server_key: [u8; 32],
    client_key: [u8; 32],
    connection_id: String,
    request_aad: String,
    send_seq: u64,
    recv_seq: u64,
}

impl BinaryStreamClientCodec {
    pub fn open_handshake(
        handshake_json: &str,
        material: &[u8],
        request_aad: &str,
        request_nonce: &str,
    ) -> anyhow::Result<Self> {
        let first: serde_json::Value = serde_json::from_str(handshake_json)?;
        anyhow::ensure!(
            first.get("seq").and_then(serde_json::Value::as_u64) == Some(0),
            "expected seq 0 binary stream handshake"
        );
        let cid = first
            .get("cid")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("missing binary stream connection id"))?
            .to_owned();
        let ciphertext = first
            .get("c")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("missing binary stream handshake ciphertext"))?;
        let server_key = derive_ws_server_key(material, &cid, request_nonce)?;
        let client_key = derive_ws_client_key(material, &cid, request_nonce)?;
        let aad0 = format!("{request_aad}\n{cid}\n0");
        let opened = open_stream_event(&server_key, 0, aad0.as_bytes(), ciphertext)?;
        let hello: serde_json::Value = serde_json::from_slice(&opened)?;
        anyhow::ensure!(
            hello.get("t").and_then(serde_json::Value::as_str) == Some("simfarm_ready"),
            "unexpected binary stream handshake marker"
        );
        Ok(Self {
            server_key,
            client_key,
            connection_id: cid,
            request_aad: request_aad.to_owned(),
            send_seq: 0,
            recv_seq: 1,
        })
    }

    fn aad(&self, seq: u64) -> String {
        format!("{}\n{}\n{}", self.request_aad, self.connection_id, seq)
    }

    pub fn seal_binary(&mut self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        let seq = self.send_seq;
        let aad = self.aad(seq);
        let out = seal_stream_bytes(&self.client_key, seq, aad.as_bytes(), plaintext)?;
        self.send_seq += 1;
        Ok(out)
    }

    pub fn open_binary(&mut self, wire: &[u8]) -> anyhow::Result<Vec<u8>> {
        let seq = self.recv_seq;
        let aad = self.aad(seq);
        let out = open_stream_bytes(&self.server_key, seq, aad.as_bytes(), wire)?;
        self.recv_seq += 1;
        Ok(out)
    }
}

pub fn seal(
    material: &[u8],
    direction: Direction,
    aad: &[u8],
    plaintext: &[u8],
    timestamp_ms: u128,
) -> anyhow::Result<Envelope> {
    seal_version(VERSION, material, direction, aad, plaintext, timestamp_ms)
}

/// Seal with the explicitly negotiated protocol. Version one is retained for
/// old clients; it does not authenticate timestamp metadata.
pub fn seal_version(
    version: u8,
    material: &[u8],
    direction: Direction,
    aad: &[u8],
    plaintext: &[u8],
    timestamp_ms: u128,
) -> anyhow::Result<Envelope> {
    let authenticated_aad = envelope_aad(version, timestamp_ms, aad)?;
    let key = derive_key(material, direction)?;
    let cipher = Aes256Gcm::new_from_slice(&key).expect("AES-256 key has fixed length");
    let nonce_bytes = Nonce::generate();
    let ciphertext = cipher
        .encrypt(
            &nonce_bytes,
            Payload {
                msg: plaintext,
                aad: &authenticated_aad,
            },
        )
        .map_err(|_| anyhow!("transport encryption failed"))?;
    Ok(Envelope {
        version,
        timestamp_ms,
        nonce: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(nonce_bytes),
        ciphertext: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ciphertext),
    })
}

/// Why an envelope did not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// It authenticated, but its timestamp is outside [`MAX_CLOCK_SKEW_MS`]
    /// of now: the two clocks disagree. Said only of an envelope that did
    /// authenticate, so the distinction reaches nobody but the key's holder.
    Expired,
    /// Malformed, tampered with, or sealed under another key.
    Invalid,
}

pub fn open(
    material: &[u8],
    direction: Direction,
    aad: &[u8],
    envelope: &Envelope,
    now_ms: u128,
) -> anyhow::Result<Vec<u8>> {
    open_checked(material, direction, aad, envelope, now_ms).map_err(|error| match error {
        OpenError::Expired => anyhow!("transport envelope expired"),
        OpenError::Invalid => anyhow!("transport authentication failed"),
    })
}

/// [`open`], telling a stale envelope from a bad one. The ciphertext is
/// authenticated first and the timestamp judged after, so `Expired` is
/// never said of an envelope that did not open.
pub fn open_checked(
    material: &[u8],
    direction: Direction,
    aad: &[u8],
    envelope: &Envelope,
    now_ms: u128,
) -> Result<Vec<u8>, OpenError> {
    let authenticated_aad = envelope_aad(envelope.version, envelope.timestamp_ms, aad)
        .map_err(|_| OpenError::Invalid)?;
    let nonce = nonce_bytes(&envelope.nonce).map_err(|_| OpenError::Invalid)?;
    let ciphertext = decode_key(&envelope.ciphertext).map_err(|_| OpenError::Invalid)?;
    let key = derive_key(material, direction).map_err(|_| OpenError::Invalid)?;
    let cipher = Aes256Gcm::new_from_slice(&key).expect("AES-256 key has fixed length");
    let plaintext = cipher
        .decrypt(
            &Nonce::try_from(nonce.as_slice()).map_err(|_| OpenError::Invalid)?,
            Payload {
                msg: &ciphertext,
                aad: &authenticated_aad,
            },
        )
        .map_err(|_| OpenError::Invalid)?;
    if !timestamp_is_fresh(envelope.timestamp_ms, now_ms) {
        return Err(OpenError::Expired);
    }
    Ok(plaintext)
}

pub(crate) fn timestamp_is_fresh(timestamp_ms: u128, now_ms: u128) -> bool {
    now_ms.abs_diff(timestamp_ms) <= MAX_CLOCK_SKEW_MS
}

/// One cryptographic identity, independent of accepted Base64 spelling.
pub(crate) fn nonce_bytes(encoded: &str) -> anyhow::Result<[u8; 12]> {
    decode_key(encoded)?
        .try_into()
        .map_err(|_| anyhow!("invalid transport nonce"))
}

fn envelope_aad(version: u8, timestamp_ms: u128, aad: &[u8]) -> anyhow::Result<Vec<u8>> {
    match version {
        VERSION => Ok(aad.to_vec()),
        VERSION_V2 => {
            let mut bound = format!("muqun-transport-v2\n{timestamp_ms}\n").into_bytes();
            bound.extend_from_slice(aad);
            Ok(bound)
        }
        _ => Err(anyhow!("unsupported transport version")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_binds_direction_and_aad() {
        let key = [7_u8; 32];
        let envelope = seal(
            &key,
            Direction::Request,
            b"POST /api/test",
            b"secret",
            1_000,
        )
        .unwrap();
        assert_eq!(
            open(
                &key,
                Direction::Request,
                b"POST /api/test",
                &envelope,
                1_001
            )
            .unwrap(),
            b"secret"
        );
        assert!(open(
            &key,
            Direction::Response,
            b"POST /api/test",
            &envelope,
            1_001
        )
        .is_err());
        assert!(open(&key, Direction::Request, b"GET /api/test", &envelope, 1_001).is_err());
    }

    /// The wire fixture the app's `sse-record.test.ts` opens too. If either
    /// side drifts -- salt, info shape, nonce layout, AAD -- this is the test
    /// that names the disagreement instead of a phone that silently reconnects
    /// forever.
    #[test]
    fn stream_event_fixture_matches_the_app_side() {
        let material: Vec<u8> = (1..=32).collect();
        let key = derive_stream_key(&material, "stream-fixture", "req-nonce-fixture").unwrap();
        assert_eq!(
            key,
            [
                0xa5, 0x1b, 0x22, 0x38, 0xd4, 0xdd, 0xd0, 0xf6, 0x66, 0xa9, 0xbe, 0x3b, 0x93, 0x31,
                0x69, 0x1a, 0xb5, 0x42, 0xfd, 0xee, 0xb2, 0x4a, 0x4c, 0xa2, 0xab, 0x7c, 0x1a, 0xda,
                0xb6, 0xdc, 0x7c, 0x63,
            ]
        );
        let aad = b"GET /api/sessions/main/events?types=pane_updated\nstream-fixture\n7";
        let sealed =
            seal_stream_event(&key, 7, aad, b"{\"event\":\"herdr\",\"data\":\"hello\"}").unwrap();
        assert_eq!(
            sealed,
            "0afg46aA-yj6Uts5xXCCNP5EbDcFekXZzFWOTuUoD8vWBTvoYRZrlSBcnLS4VK9g"
        );
        assert_eq!(
            open_stream_event(&key, 7, aad, &sealed).unwrap(),
            b"{\"event\":\"herdr\",\"data\":\"hello\"}"
        );
    }

    /// The `GET /api/ws` worked example in `docs/agent-api.md`, both
    /// directions. Checked against an independent Node `crypto` implementation
    /// when it was written; the App's socket codec should replay it verbatim.
    #[test]
    fn websocket_frame_fixture_matches_the_documented_vector() {
        let material: Vec<u8> = (1..=32).collect();
        let hex = |key: &[u8; 32]| key.iter().map(|b| format!("{b:02x}")).collect::<String>();

        let server = derive_ws_server_key(&material, "conn-fixture", "req-nonce-fixture").unwrap();
        assert_eq!(
            hex(&server),
            "b2154a41fe5ff8e4d2d48e2452f5ae1ac7db5dde927a6a836cff95affd0617c4"
        );
        let aad = b"GET /api/ws\nconn-fixture\n3";
        let sealed = seal_stream_event(&server, 3, aad, br#"{"t":"pong"}"#).unwrap();
        assert_eq!(sealed, "OEEP-5TQCD9LdcHsM3giEcyEyokt8XYFIAIRqw");
        assert_eq!(
            open_stream_event(&server, 3, aad, &sealed).unwrap(),
            br#"{"t":"pong"}"#
        );

        let client = derive_ws_client_key(&material, "conn-fixture", "req-nonce-fixture").unwrap();
        assert_eq!(
            hex(&client),
            "9bce31da785ad2c07b7a1778afc4c1e1ae044ffd3628e917830c069a07065f1d"
        );
        let aad = b"GET /api/ws\nconn-fixture\n0";
        let sealed = seal_stream_event(&client, 0, aad, br#"{"t":"ping"}"#).unwrap();
        assert_eq!(sealed, "V6OgtEmv9QE7CX2BmkcpLomsJYuJgW0aMASrVA");

        // The two directions, and the SSE stream of the same ids, are three
        // different keys: nothing sealed for one opens as another.
        assert_ne!(server, client);
        assert_ne!(
            server,
            derive_stream_key(&material, "conn-fixture", "req-nonce-fixture").unwrap()
        );
        assert!(open_stream_event(&server, 0, aad, &sealed).is_err());
    }

    #[test]
    fn stream_events_refuse_reorder_replay_and_foreign_streams() {
        let material = [3_u8; 32];
        let key = derive_stream_key(&material, "sid-a", "nonce-a").unwrap();
        let sealed = seal_stream_event(&key, 0, b"aad\nsid-a\n0", b"first").unwrap();
        assert_eq!(
            open_stream_event(&key, 0, b"aad\nsid-a\n0", &sealed).unwrap(),
            b"first"
        );
        // A different seq is a different nonce and a different AAD: both fail.
        assert!(open_stream_event(&key, 1, b"aad\nsid-a\n0", &sealed).is_err());
        assert!(open_stream_event(&key, 0, b"aad\nsid-a\n1", &sealed).is_err());
        // The same event under another connection's key never opens: replaying
        // a captured stream into a new request is the attack this closes.
        let other = derive_stream_key(&material, "sid-a", "nonce-b").unwrap();
        assert!(open_stream_event(&other, 0, b"aad\nsid-a\n0", &sealed).is_err());
        let foreign = derive_stream_key(&material, "sid-b", "nonce-a").unwrap();
        assert!(open_stream_event(&foreign, 0, b"aad\nsid-a\n0", &sealed).is_err());
    }

    #[test]
    fn rejects_expired_and_tampered_envelopes() {
        let key = [9_u8; 32];
        let mut envelope = seal(&key, Direction::Request, b"aad", b"secret", 1_000).unwrap();
        assert!(open(
            &key,
            Direction::Request,
            b"aad",
            &envelope,
            1_000 + MAX_CLOCK_SKEW_MS + 1
        )
        .is_err());
        envelope.ciphertext.push('A');
        assert!(open(&key, Direction::Request, b"aad", &envelope, 1_000).is_err());
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;

    #[test]
    fn freshness_is_inclusive_and_overflow_safe() {
        for version in SUPPORTED_VERSIONS {
            let key = [23; 32];
            let envelope = seal_version(
                version,
                &key,
                Direction::Request,
                b"aad",
                b"body",
                1_000_000,
            )
            .unwrap();
            for now in [700_000, 1_300_000] {
                assert_eq!(
                    open(&key, Direction::Request, b"aad", &envelope, now).unwrap(),
                    b"body"
                );
            }
            for now in [699_999, 1_300_001, u128::MAX] {
                assert!(open(&key, Direction::Request, b"aad", &envelope, now).is_err());
            }
            let extreme = seal_version(
                version,
                &key,
                Direction::Request,
                b"aad",
                b"body",
                u128::MAX,
            )
            .unwrap();
            assert!(open(&key, Direction::Request, b"aad", &extreme, 1_000_000).is_err());
        }
    }

    #[test]
    fn metadata_route_direction_and_ciphertext_are_authenticated() {
        let key = [23; 32];
        let original = seal_version(
            2,
            &key,
            Direction::Request,
            b"GET /health",
            b"fixture",
            1000,
        )
        .unwrap();
        assert_eq!(
            open(&key, Direction::Request, b"GET /health", &original, 1000).unwrap(),
            b"fixture"
        );
        let mut changed = original.clone();
        changed.timestamp_ms = 1001;
        assert!(open(&key, Direction::Request, b"GET /health", &changed, 1001).is_err());
        changed = original.clone();
        changed.version = 1;
        assert!(open(&key, Direction::Request, b"GET /health", &changed, 1000).is_err());
        assert!(open(&key, Direction::Response, b"GET /health", &original, 1000).is_err());
        assert!(open(&key, Direction::Request, b"POST /health", &original, 1000).is_err());
        changed = original.clone();
        changed.ciphertext.replace_range(
            0..1,
            if changed.ciphertext.starts_with('A') {
                "B"
            } else {
                "A"
            },
        );
        assert!(open(&key, Direction::Request, b"GET /health", &changed, 1000).is_err());
        assert!(open(
            &key,
            Direction::Request,
            b"GET /health",
            &original,
            1000 + MAX_CLOCK_SKEW_MS + 1
        )
        .is_err());
    }

    #[test]
    fn javascript_v2_fixture_opens_with_the_same_protocol() {
        let key: Vec<u8> = (0..32).collect();
        let envelope = Envelope {
            version: 2,
            timestamp_ms: 1700000000000,
            nonce: "CwwNDg8QERITFBUW".into(),
            ciphertext: "JjVMzuXR1pmBl4rHrkekRD_tm8rxctorFn0Uwpp3f39AzhRBTjuS-3emocypEWjn-ZAd"
                .into(),
        };
        assert_eq!(
            open(
                &key,
                Direction::Request,
                b"GET /health",
                &envelope,
                1700000000000
            )
            .unwrap(),
            br#"{"token":"fixture-token","body":""}"#
        );
    }

    #[test]
    fn accepted_nonce_spellings_have_one_identity() {
        let nonce = [255; 12];
        let url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(nonce);
        let standard = base64::engine::general_purpose::STANDARD.encode(nonce);
        assert_ne!(url, standard);
        assert_eq!(nonce_bytes(&url).unwrap(), nonce_bytes(&standard).unwrap());
    }

    #[test]
    fn binary_stream_codec_seals_and_authenticates_ordered_frames() {
        let material = [42_u8; 32];
        let aad = "GET /api/simfarm/8801/ws";
        let nonce = "req-nonce-simfarm";
        let (mut server, handshake) =
            BinaryStreamServerCodec::new(&material, aad, nonce, "cid-simfarm-1").unwrap();
        let mut client =
            BinaryStreamClientCodec::open_handshake(&handshake, &material, aad, nonce).unwrap();

        let video_frame = vec![0x01, 0x00, 0x02, 0xff, 0xd8, 0xff, 0xd9];
        let sealed_video = server.seal_binary(&video_frame).unwrap();
        assert_eq!(sealed_video.len(), video_frame.len() + 24);
        assert_eq!(client.open_binary(&sealed_video).unwrap(), video_frame);
        // Replay of the same frame fails strict sequence check.
        assert!(client.open_binary(&sealed_video).is_err());

        let touch_frame = vec![0x02, 0x00, 0x10, 0x00, 0x3f, 0x00, 0x00, 0x00];
        let sealed_touch = client.seal_binary(&touch_frame).unwrap();
        let mut tampered = sealed_touch.clone();
        *tampered.last_mut().unwrap() ^= 0x01;
        assert!(server.open_binary(&tampered).is_err());
        assert_eq!(server.open_binary(&sealed_touch).unwrap(), touch_frame);
    }
}
