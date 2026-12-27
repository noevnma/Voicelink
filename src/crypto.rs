use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    aead::{Aead, AeadInPlace, KeyInit, Payload},
    ChaCha20Poly1305, Nonce, Tag,
};
use rand::{rngs::OsRng, RngCore};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use thiserror::Error;
use zeroize::Zeroizing;

/// Wire protocol magic header ("VLK1" = VoiceLink v1).
pub const PROTOCOL_MAGIC: [u8; 4] = *b"VLK1";
pub const AUDIO_HEADER_LEN: usize = 16; // magic(4) + type(1) + codec(1) + ch(1) + flags(1) + seq(8)
pub const VIDEO_HEADER_LEN: usize = 13; // magic(4) + type(1) + seq(8)
pub const CAMERA_HEADER_LEN: usize = 13; // magic(4) + type(1) + seq(8)
pub const AEAD_TAG_LEN: usize = 16;

/// Wire packet type discriminants.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    Hello = 0x01,
    Challenge = 0x02,
    AuthResponse = 0x03,
    AuthOk = 0x04,
    AuthReject = 0x05,
    Audio = 0x10,
    Ping = 0x11,
    Pong = 0x12,
    Disconnect = 0x13,
    P2pMeta = 0x15,
    Video = 0x16,
    KeyRatchet = 0x17,
    Camera = 0x18,
}

impl PacketType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::Hello),
            0x02 => Some(Self::Challenge),
            0x03 => Some(Self::AuthResponse),
            0x04 => Some(Self::AuthOk),
            0x05 => Some(Self::AuthReject),
            0x10 => Some(Self::Audio),
            0x11 => Some(Self::Ping),
            0x12 => Some(Self::Pong),
            0x13 => Some(Self::Disconnect),
            0x15 => Some(Self::P2pMeta),
            0x16 => Some(Self::Video),
            0x17 => Some(Self::KeyRatchet),
            0x18 => Some(Self::Camera),
            _ => None,
        }
    }
}

/// Reason codes returned on `AuthReject`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRejectReason {
    WrongPassword = 1,
    RateLimited = 2,
    SessionBusy = 3,
    ProtocolMismatch = 4,
}

impl AuthRejectReason {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::WrongPassword,
            2 => Self::RateLimited,
            3 => Self::SessionBusy,
            _ => Self::ProtocolMismatch,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::WrongPassword => "Authentication rejected: incorrect password.",
            Self::RateLimited => "Too many failed attempts — temporarily rate-limited by receiver.",
            Self::SessionBusy => "Receiver already has an active streaming session.",
            Self::ProtocolMismatch => "Protocol or audio configuration mismatch.",
        }
    }
}

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("Key derivation failed: {0}")]
    KdfFailed(String),
    #[error("AEAD encryption failed")]
    EncryptFailed,
    #[error("Authentication or decryption failed")]
    DecryptFailed,
    #[error("Malformed packet")]
    MalformedPacket,
    #[error("Sequence number exhausted; reconnect required")]
    NonceExhausted,
}

/// 256-bit session key securely zeroized on drop.
/// Never logs raw key bytes.
pub struct SessionKey {
    bytes: Zeroizing<[u8; 32]>,
    fingerprint: String,
}

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionKey")
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

impl SessionKey {
    /// Derive a 256-bit key using Argon2id (OWASP-tuned interactive parameters:
    /// 19 MiB memory, 2 iterations, 1 lane).
    pub fn derive(password: &str, salt: &[u8; 16]) -> Result<Self, CryptoError> {
        let params = Params::new(19_456, 2, 1, Some(32))
            .map_err(|e| CryptoError::KdfFailed(e.to_string()))?;
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

        let mut raw = Zeroizing::new([0u8; 32]);
        argon2
            .hash_password_into(password.as_bytes(), salt, raw.as_mut())
            .map_err(|e| CryptoError::KdfFailed(e.to_string()))?;

        Self::from_raw(raw)
    }

    fn from_raw(raw: Zeroizing<[u8; 32]>) -> Result<Self, CryptoError> {
        // Derive a non-secret 32-bit display fingerprint using an AEAD tag over a fixed label
        let cipher = ChaCha20Poly1305::new(raw.as_ref().into());
        let fp_nonce = Nonce::from_slice(&[0xF0; 12]);
        let fp_tag = cipher
            .encrypt(
                fp_nonce,
                Payload {
                    msg: b"",
                    aad: b"VOICELINK-KEY-FINGERPRINT-V1",
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        let fingerprint = format!(
            "{:02X}{:02X}-{:02X}{:02X}",
            fp_tag[0], fp_tag[1], fp_tag[2], fp_tag[3]
        );

        Ok(Self {
            bytes: raw,
            fingerprint,
        })
    }

    /// Derive a unique per-session 256-bit subkey bound to the handshake transcript
    /// (`host_nonce`, `server_challenge`, `nonce_prefix`) so every session uses an
    /// independent AEAD key even across reconnects.
    pub fn derive_session_subkey(
        &self,
        host_nonce: &[u8; 16],
        server_challenge: &[u8; 16],
        nonce_prefix: &[u8; 4],
    ) -> Result<Self, CryptoError> {
        let cipher = self.cipher();
        let mut aad = [0u8; 21 + 16 + 16 + 4];
        aad[0..21].copy_from_slice(b"VOICELINK-SUBKEY-1-V1");
        aad[21..37].copy_from_slice(host_nonce);
        aad[37..53].copy_from_slice(server_challenge);
        aad[53..57].copy_from_slice(nonce_prefix);

        let mut n1 = [0u8; 12];
        n1[0] = 0xC1;
        n1[1..12].copy_from_slice(&host_nonce[0..11]);
        let t1 = cipher
            .encrypt(
                Nonce::from_slice(&n1),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        aad[0..21].copy_from_slice(b"VOICELINK-SUBKEY-2-V1");
        let mut n2 = [0u8; 12];
        n2[0] = 0xC2;
        n2[1..12].copy_from_slice(&server_challenge[0..11]);
        let t2 = cipher
            .encrypt(
                Nonce::from_slice(&n2),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        if t1.len() != 16 || t2.len() != 16 {
            return Err(CryptoError::EncryptFailed);
        }

        let mut raw = Zeroizing::new([0u8; 32]);
        raw[0..16].copy_from_slice(&t1);
        raw[16..32].copy_from_slice(&t2);
        Self::from_raw(raw)
    }

    /// Derive a domain-separated 256-bit subkey dedicated exclusively to encrypted video frames
    /// so high-rate video traffic never shares an AEAD key with voice/control packets.
    pub fn derive_video_subkey(&self, nonce_prefix: &[u8; 4]) -> Result<Self, CryptoError> {
        let cipher = self.cipher();
        let mut aad = [0u8; 21 + 4];
        aad[0..21].copy_from_slice(b"VOICELINK-VIDKEY-1-V1");
        aad[21..25].copy_from_slice(nonce_prefix);

        let mut n1 = [0u8; 12];
        n1[0] = 0xC3;
        n1[1..5].copy_from_slice(nonce_prefix);
        let t1 = cipher
            .encrypt(
                Nonce::from_slice(&n1),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        aad[0..21].copy_from_slice(b"VOICELINK-VIDKEY-2-V1");
        let mut n2 = [0u8; 12];
        n2[0] = 0xC4;
        n2[1..5].copy_from_slice(nonce_prefix);
        let t2 = cipher
            .encrypt(
                Nonce::from_slice(&n2),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        if t1.len() != 16 || t2.len() != 16 {
            return Err(CryptoError::EncryptFailed);
        }

        let mut raw = Zeroizing::new([0u8; 32]);
        raw[0..16].copy_from_slice(&t1);
        raw[16..32].copy_from_slice(&t2);
        Self::from_raw(raw)
    }

    /// Derive a domain-separated 256-bit subkey dedicated exclusively to encrypted camera frames
    /// so webcam traffic never shares an AEAD key or nonce domain with voice or screen sharing.
    pub fn derive_camera_subkey(&self, nonce_prefix: &[u8; 4]) -> Result<Self, CryptoError> {
        let cipher = self.cipher();
        let mut aad = [0u8; 21 + 4];
        aad[0..21].copy_from_slice(b"VOICELINK-CAMKEY-1-V1");
        aad[21..25].copy_from_slice(nonce_prefix);

        let mut n1 = [0u8; 12];
        n1[0] = 0xC5;
        n1[1..5].copy_from_slice(nonce_prefix);
        let t1 = cipher
            .encrypt(
                Nonce::from_slice(&n1),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        aad[0..21].copy_from_slice(b"VOICELINK-CAMKEY-2-V1");
        let mut n2 = [0u8; 12];
        n2[0] = 0xC6;
        n2[1..5].copy_from_slice(nonce_prefix);
        let t2 = cipher
            .encrypt(
                Nonce::from_slice(&n2),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        if t1.len() != 16 || t2.len() != 16 {
            return Err(CryptoError::EncryptFailed);
        }

        let mut raw = Zeroizing::new([0u8; 32]);
        raw[0..16].copy_from_slice(&t1);
        raw[16..32].copy_from_slice(&t2);
        Self::from_raw(raw)
    }

    /// Derive a forward-secret camera subkey bound to the ephemeral X25519 exchange.
    pub fn derive_pfs_camera_subkey(
        &self,
        shared_secret: &[u8; 32],
        host_eph_pub: &[u8; 32],
        joiner_eph_pub: &[u8; 32],
    ) -> Result<Self, CryptoError> {
        let cipher = self.cipher();
        let mut aad = [0u8; 21 + 32 + 32 + 32];
        aad[0..21].copy_from_slice(b"VOICELINK-PFSCAM-1-V1");
        aad[21..53].copy_from_slice(shared_secret);
        aad[53..85].copy_from_slice(host_eph_pub);
        aad[85..117].copy_from_slice(joiner_eph_pub);

        let mut n1 = [0u8; 12];
        n1[0] = 0xD5;
        n1[1..12].copy_from_slice(&host_eph_pub[0..11]);
        let t1 = cipher
            .encrypt(
                Nonce::from_slice(&n1),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        aad[0..21].copy_from_slice(b"VOICELINK-PFSCAM-2-V1");
        let mut n2 = [0u8; 12];
        n2[0] = 0xD6;
        n2[1..12].copy_from_slice(&joiner_eph_pub[0..11]);
        let t2 = cipher
            .encrypt(
                Nonce::from_slice(&n2),
                Payload {
                    msg: b"",
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        aad.fill(0);

        if t1.len() != 16 || t2.len() != 16 {
            return Err(CryptoError::EncryptFailed);
        }
        let mut raw = Zeroizing::new([0u8; 32]);
        raw[0..16].copy_from_slice(&t1);
        raw[16..32].copy_from_slice(&t2);
        Self::from_raw(raw)
    }

    /// Mix an authenticated ephemeral X25519 shared secret with the active transcript subkey
    /// to derive forward-secret `(audio_key, video_key)` pairs.
    pub fn derive_pfs_subkeys(
        &self,
        shared_secret: &[u8; 32],
        host_eph_pub: &[u8; 32],
        joiner_eph_pub: &[u8; 32],
    ) -> Result<(Self, Self), CryptoError> {
        let cipher = self.cipher();
        let derive_one =
            |label1: &[u8; 21], label2: &[u8; 21], d1: u8, d2: u8| -> Result<Self, CryptoError> {
                let mut aad = [0u8; 21 + 32 + 32 + 32];
                aad[0..21].copy_from_slice(label1);
                aad[21..53].copy_from_slice(shared_secret);
                aad[53..85].copy_from_slice(host_eph_pub);
                aad[85..117].copy_from_slice(joiner_eph_pub);

                let mut n1 = [0u8; 12];
                n1[0] = d1;
                n1[1..12].copy_from_slice(&host_eph_pub[0..11]);
                let t1 = cipher
                    .encrypt(
                        Nonce::from_slice(&n1),
                        Payload {
                            msg: b"",
                            aad: &aad,
                        },
                    )
                    .map_err(|_| CryptoError::EncryptFailed)?;

                aad[0..21].copy_from_slice(label2);
                let mut n2 = [0u8; 12];
                n2[0] = d2;
                n2[1..12].copy_from_slice(&joiner_eph_pub[0..11]);
                let t2 = cipher
                    .encrypt(
                        Nonce::from_slice(&n2),
                        Payload {
                            msg: b"",
                            aad: &aad,
                        },
                    )
                    .map_err(|_| CryptoError::EncryptFailed)?;

                // Zeroize shared secret copy inside stack AAD buffer immediately
                aad.fill(0);

                if t1.len() != 16 || t2.len() != 16 {
                    return Err(CryptoError::EncryptFailed);
                }
                let mut raw = Zeroizing::new([0u8; 32]);
                raw[0..16].copy_from_slice(&t1);
                raw[16..32].copy_from_slice(&t2);
                Self::from_raw(raw)
            };

        let audio_key = derive_one(
            b"VOICELINK-PFSAUD-1-V1",
            b"VOICELINK-PFSAUD-2-V1",
            0xD1,
            0xD2,
        )?;
        let video_key = derive_one(
            b"VOICELINK-PFSVID-1-V1",
            b"VOICELINK-PFSVID-2-V1",
            0xD3,
            0xD4,
        )?;
        Ok((audio_key, video_key))
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Create a zeroize-protected clone of this session key (for directional full-duplex ciphers).
    pub fn clone_key(&self) -> Self {
        Self {
            bytes: Zeroizing::new(*self.bytes),
            fingerprint: self.fingerprint.clone(),
        }
    }

    fn cipher(&self) -> ChaCha20Poly1305 {
        ChaCha20Poly1305::new(self.bytes.as_ref().into())
    }
}

/// Active authenticated encryption context for an established session.
/// Wipes key material on drop.
pub struct SessionCipher {
    key: SessionKey,
    nonce_prefix: [u8; 4],
}

impl SessionCipher {
    pub fn new(key: SessionKey, mut nonce_prefix: [u8; 4]) -> Self {
        // Reserve top byte < 0xA0 for audio traffic so domain-separated control nonces
        // (0xA1, 0xA2, 0xB1, 0xB2, 0xB3, 0xB4, 0xF0) can never collide with audio nonces.
        nonce_prefix[0] &= 0x7F;
        Self { key, nonce_prefix }
    }

    pub fn fingerprint(&self) -> &str {
        self.key.fingerprint()
    }

    fn build_audio_nonce(&self, seq: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[0..4].copy_from_slice(&self.nonce_prefix);
        nonce[4..12].copy_from_slice(&seq.to_le_bytes());
        nonce
    }

    fn build_control_nonce(&self, domain: u8, seq: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[0] = domain;
        nonce[1..4].copy_from_slice(&self.nonce_prefix[1..4]);
        nonce[4..12].copy_from_slice(&seq.to_le_bytes());
        nonce
    }

    /// Encrypt an audio payload into a complete wire packet with zero heap allocations
    /// once `out_buf` has sufficient capacity.
    pub fn encrypt_audio(
        &self,
        seq: u64,
        codec_id: u8,
        channels: u8,
        flags: u8,
        plaintext: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        if seq == u64::MAX {
            return Err(CryptoError::NonceExhausted);
        }

        let mut header = [0u8; AUDIO_HEADER_LEN];
        header[0..4].copy_from_slice(&PROTOCOL_MAGIC);
        header[4] = PacketType::Audio as u8;
        header[5] = codec_id;
        header[6] = channels;
        header[7] = flags;
        header[8..16].copy_from_slice(&seq.to_le_bytes());

        let nonce_bytes = self.build_audio_nonce(seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let cipher = self.key.cipher();

        out_buf.clear();
        out_buf.reserve(AUDIO_HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        out_buf.extend_from_slice(&header);
        out_buf.extend_from_slice(plaintext);

        let tag = cipher
            .encrypt_in_place_detached(nonce, &header, &mut out_buf[AUDIO_HEADER_LEN..])
            .map_err(|_| CryptoError::EncryptFailed)?;
        out_buf.extend_from_slice(tag.as_slice());
        Ok(())
    }

    /// Parse header metadata of an audio packet (prior to AEAD verification)
    /// so the replay window can quickly reject obvious duplicates.
    pub fn peek_audio_header(packet: &[u8]) -> Result<AudioPacketHeader, CryptoError> {
        if packet.len() < AUDIO_HEADER_LEN + AEAD_TAG_LEN {
            return Err(CryptoError::MalformedPacket);
        }
        if packet[0..4] != PROTOCOL_MAGIC || packet[4] != PacketType::Audio as u8 {
            return Err(CryptoError::MalformedPacket);
        }
        let seq = u64::from_le_bytes(
            packet[8..16]
                .try_into()
                .map_err(|_| CryptoError::MalformedPacket)?,
        );
        Ok(AudioPacketHeader {
            codec_id: packet[5],
            channels: packet[6],
            flags: packet[7],
            seq,
        })
    }

    /// Decrypt and authenticate an audio packet into a caller-owned reusable buffer
    /// (zero heap allocations in the hot path once `out_buf` has capacity).
    pub fn decrypt_audio_into(
        &self,
        packet: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<AudioPacketHeader, CryptoError> {
        let header = Self::peek_audio_header(packet)?;
        let aad = &packet[0..AUDIO_HEADER_LEN];
        let body_end = packet.len() - AEAD_TAG_LEN;
        let ct_body = &packet[AUDIO_HEADER_LEN..body_end];
        let tag = Tag::from_slice(&packet[body_end..]);

        let nonce_bytes = self.build_audio_nonce(header.seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let cipher = self.key.cipher();

        out_buf.clear();
        out_buf.extend_from_slice(ct_body);
        if cipher
            .decrypt_in_place_detached(nonce, aad, out_buf.as_mut_slice(), tag)
            .is_err()
        {
            out_buf.clear();
            return Err(CryptoError::DecryptFailed);
        }

        Ok(header)
    }

    /// Decrypt and authenticate an audio packet.
    #[allow(dead_code)]
    pub fn decrypt_audio(
        &self,
        packet: &[u8],
    ) -> Result<(AudioPacketHeader, Vec<u8>), CryptoError> {
        let mut out =
            Vec::with_capacity(packet.len().saturating_sub(AUDIO_HEADER_LEN + AEAD_TAG_LEN));
        let header = self.decrypt_audio_into(packet, &mut out)?;
        Ok((header, out))
    }

    /// Encrypt a Ping, Pong, or Disconnect control packet.
    pub fn encrypt_control(
        &self,
        pkt_type: PacketType,
        seq: u64,
        payload_bytes: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let domain = match pkt_type {
            PacketType::Ping => 0xB1,
            PacketType::Pong => 0xB2,
            PacketType::Disconnect => 0xB3,
            PacketType::P2pMeta => 0xB5,
            PacketType::Video => 0xB6,
            PacketType::KeyRatchet => 0xB7,
            PacketType::Camera => 0xB8,
            _ => return Err(CryptoError::MalformedPacket),
        };

        let mut header = [0u8; 13];
        header[0..4].copy_from_slice(&PROTOCOL_MAGIC);
        header[4] = pkt_type as u8;
        header[5..13].copy_from_slice(&seq.to_le_bytes());

        let nonce_bytes = self.build_control_nonce(domain, seq);
        let cipher = self.key.cipher();
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: payload_bytes,
                    aad: &header,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        let mut out = Vec::with_capacity(header.len() + ct.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt and verify a Ping, Pong, or Disconnect control packet.
    pub fn decrypt_control(
        &self,
        packet: &[u8],
    ) -> Result<(PacketType, u64, Vec<u8>), CryptoError> {
        if packet.len() < 13 + AEAD_TAG_LEN || packet[0..4] != PROTOCOL_MAGIC {
            return Err(CryptoError::MalformedPacket);
        }
        let pkt_type = PacketType::from_u8(packet[4]).ok_or(CryptoError::MalformedPacket)?;
        let domain = match pkt_type {
            PacketType::Ping => 0xB1,
            PacketType::Pong => 0xB2,
            PacketType::Disconnect => 0xB3,
            PacketType::P2pMeta => 0xB5,
            PacketType::Video => 0xB6,
            PacketType::KeyRatchet => 0xB7,
            PacketType::Camera => 0xB8,
            _ => return Err(CryptoError::MalformedPacket),
        };
        let seq = u64::from_le_bytes(
            packet[5..13]
                .try_into()
                .map_err(|_| CryptoError::MalformedPacket)?,
        );

        let nonce_bytes = self.build_control_nonce(domain, seq);
        let cipher = self.key.cipher();
        let pt = cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &packet[13..],
                    aad: &packet[0..13],
                },
            )
            .map_err(|_| CryptoError::DecryptFailed)?;

        Ok((pkt_type, seq, pt))
    }

    /// Peek the 64-bit sequence number of an encrypted video packet prior to AEAD verification
    /// so `WideReplayWindow` can drop duplicate/stale packets in O(1) without decryption overhead.
    pub fn peek_video_seq(packet: &[u8]) -> Result<u64, CryptoError> {
        if packet.len() < VIDEO_HEADER_LEN + AEAD_TAG_LEN {
            return Err(CryptoError::MalformedPacket);
        }
        if packet[0..4] != PROTOCOL_MAGIC || packet[4] != PacketType::Video as u8 {
            return Err(CryptoError::MalformedPacket);
        }
        u64::from_le_bytes(
            packet[5..13]
                .try_into()
                .map_err(|_| CryptoError::MalformedPacket)?,
        )
        .pipe_ok()
    }

    /// Zero-allocation in-place video packet encryption (`VLK1 | 0x16 | seq:u64 | ciphertext | tag`).
    pub fn encrypt_video_into(
        &self,
        seq: u64,
        plaintext: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        if seq == u64::MAX {
            return Err(CryptoError::NonceExhausted);
        }

        let mut header = [0u8; VIDEO_HEADER_LEN];
        header[0..4].copy_from_slice(&PROTOCOL_MAGIC);
        header[4] = PacketType::Video as u8;
        header[5..13].copy_from_slice(&seq.to_le_bytes());

        let nonce_bytes = self.build_control_nonce(0xB6, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let cipher = self.key.cipher();

        out_buf.clear();
        out_buf.reserve(VIDEO_HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        out_buf.extend_from_slice(&header);
        out_buf.extend_from_slice(plaintext);

        let tag = cipher
            .encrypt_in_place_detached(nonce, &header, &mut out_buf[VIDEO_HEADER_LEN..])
            .map_err(|_| CryptoError::EncryptFailed)?;
        out_buf.extend_from_slice(tag.as_slice());
        Ok(())
    }

    /// Zero-allocation in-place video packet authentication & decryption into `out_buf`.
    pub fn decrypt_video_into(
        &self,
        packet: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<u64, CryptoError> {
        let seq = Self::peek_video_seq(packet)?;
        let aad = &packet[0..VIDEO_HEADER_LEN];
        let body_end = packet.len() - AEAD_TAG_LEN;
        let ct_body = &packet[VIDEO_HEADER_LEN..body_end];
        let tag = Tag::from_slice(&packet[body_end..]);

        let nonce_bytes = self.build_control_nonce(0xB6, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let cipher = self.key.cipher();

        out_buf.clear();
        out_buf.extend_from_slice(ct_body);
        if cipher
            .decrypt_in_place_detached(nonce, aad, out_buf.as_mut_slice(), tag)
            .is_err()
        {
            out_buf.clear();
            return Err(CryptoError::DecryptFailed);
        }
        Ok(seq)
    }

    /// Peek the 64-bit sequence number of an encrypted camera packet prior to AEAD verification.
    pub fn peek_camera_seq(packet: &[u8]) -> Result<u64, CryptoError> {
        if packet.len() < CAMERA_HEADER_LEN + AEAD_TAG_LEN {
            return Err(CryptoError::MalformedPacket);
        }
        if packet[0..4] != PROTOCOL_MAGIC || packet[4] != PacketType::Camera as u8 {
            return Err(CryptoError::MalformedPacket);
        }
        u64::from_le_bytes(
            packet[5..13]
                .try_into()
                .map_err(|_| CryptoError::MalformedPacket)?,
        )
        .pipe_ok()
    }

    /// Zero-allocation in-place camera packet encryption (`VLK1 | 0x18 | seq:u64 | ciphertext | tag`).
    pub fn encrypt_camera_into(
        &self,
        seq: u64,
        plaintext: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        if seq == u64::MAX {
            return Err(CryptoError::NonceExhausted);
        }

        let mut header = [0u8; CAMERA_HEADER_LEN];
        header[0..4].copy_from_slice(&PROTOCOL_MAGIC);
        header[4] = PacketType::Camera as u8;
        header[5..13].copy_from_slice(&seq.to_le_bytes());

        let nonce_bytes = self.build_control_nonce(0xB8, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let cipher = self.key.cipher();

        out_buf.clear();
        out_buf.reserve(CAMERA_HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        out_buf.extend_from_slice(&header);
        out_buf.extend_from_slice(plaintext);

        let tag = cipher
            .encrypt_in_place_detached(nonce, &header, &mut out_buf[CAMERA_HEADER_LEN..])
            .map_err(|_| CryptoError::EncryptFailed)?;
        out_buf.extend_from_slice(tag.as_slice());
        Ok(())
    }

    /// Zero-allocation in-place camera packet authentication & decryption into `out_buf`.
    pub fn decrypt_camera_into(
        &self,
        packet: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<u64, CryptoError> {
        let seq = Self::peek_camera_seq(packet)?;
        let aad = &packet[0..CAMERA_HEADER_LEN];
        let body_end = packet.len() - AEAD_TAG_LEN;
        let ct_body = &packet[CAMERA_HEADER_LEN..body_end];
        let tag = Tag::from_slice(&packet[body_end..]);

        let nonce_bytes = self.build_control_nonce(0xB8, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let cipher = self.key.cipher();

        out_buf.clear();
        out_buf.extend_from_slice(ct_body);
        if cipher
            .decrypt_in_place_detached(nonce, aad, out_buf.as_mut_slice(), tag)
            .is_err()
        {
            out_buf.clear();
            return Err(CryptoError::DecryptFailed);
        }
        Ok(seq)
    }
}

trait PipeOk: Sized {
    fn pipe_ok(self) -> Result<Self, CryptoError> {
        Ok(self)
    }
}
impl PipeOk for u64 {}

/// Pure-Rust constant-time RFC 7748 X25519 ephemeral key agreement for per-call Perfect Forward Secrecy.
pub mod x25519 {
    use super::*;

    type Fe = [i64; 16];

    /// Ephemeral X25519 secret key securely wiped from memory on drop.
    pub struct EphemeralSecret(Zeroizing<[u8; 32]>);

    impl EphemeralSecret {
        pub fn generate() -> (Self, [u8; 32]) {
            let mut sk = Zeroizing::new([0u8; 32]);
            OsRng.fill_bytes(sk.as_mut());
            let pk = basepoint_mult(&sk);
            (Self(sk), pk)
        }

        /// Compute shared secret and reject low-order / all-zero points per RFC 7748 §6.1.
        pub fn diffie_hellman(
            &self,
            peer_public: &[u8; 32],
        ) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
            let out = Zeroizing::new(scalar_mult(&self.0, peer_public));
            let mut acc = 0u8;
            for &b in out.iter() {
                acc |= b;
            }
            if acc == 0 {
                return Err(CryptoError::DecryptFailed);
            }
            Ok(out)
        }
    }

    pub fn basepoint_mult(scalar: &[u8; 32]) -> [u8; 32] {
        let mut base = [0u8; 32];
        base[0] = 9;
        scalar_mult(scalar, &base)
    }

    pub fn scalar_mult(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
        let mut k = Zeroizing::new(*scalar);
        k[0] &= 248;
        k[31] &= 127;
        k[31] |= 64;

        let x_1 = unpack25519(point);
        let mut x_2: Fe = [0; 16];
        x_2[0] = 1;
        let mut z_2: Fe = [0; 16];
        let mut x_3: Fe = x_1;
        let mut z_3: Fe = [0; 16];
        z_3[0] = 1;

        let mut a24: Fe = [0; 16];
        a24[0] = 0xdb41;
        a24[1] = 1; // 121665 = (486662 - 2) / 4

        let mut swap: i64 = 0;
        for t in (0..255).rev() {
            let k_t = ((k[t >> 3] >> (t & 7)) & 1) as i64;
            swap ^= k_t;
            cswap(&mut x_2, &mut x_3, swap);
            cswap(&mut z_2, &mut z_3, swap);
            swap = k_t;

            let a = fe_add(&x_2, &z_2);
            let aa = fe_mul(&a, &a);
            let b = fe_sub(&x_2, &z_2);
            let bb = fe_mul(&b, &b);
            let e = fe_sub(&aa, &bb);
            let c = fe_add(&x_3, &z_3);
            let d = fe_sub(&x_3, &z_3);
            let da = fe_mul(&d, &a);
            let cb = fe_mul(&c, &b);

            let sum = fe_add(&da, &cb);
            let diff = fe_sub(&da, &cb);
            x_3 = fe_mul(&sum, &sum);
            let diff_sq = fe_mul(&diff, &diff);
            z_3 = fe_mul(&x_1, &diff_sq);

            x_2 = fe_mul(&aa, &bb);
            let a24_e = fe_mul(&a24, &e);
            let inner = fe_add(&aa, &a24_e);
            z_2 = fe_mul(&e, &inner);
        }
        cswap(&mut x_2, &mut x_3, swap);
        cswap(&mut z_2, &mut z_3, swap);

        let inv_z = fe_inv(&z_2);
        let res = fe_mul(&x_2, &inv_z);
        pack25519(&res)
    }

    #[inline]
    fn cswap(p: &mut Fe, q: &mut Fe, b: i64) {
        let mask = !(b - 1);
        for i in 0..16 {
            let t = mask & (p[i] ^ q[i]);
            p[i] ^= t;
            q[i] ^= t;
        }
    }

    #[inline]
    fn car25519(o: &mut Fe) {
        for i in 0..16 {
            o[i] += 1 << 16;
            let c = o[i] >> 16;
            if i < 15 {
                o[i + 1] += c - 1;
            } else {
                o[0] += 38 * (c - 1);
            }
            o[i] -= c << 16;
        }
    }

    #[inline]
    fn fe_add(a: &Fe, b: &Fe) -> Fe {
        let mut o = [0i64; 16];
        for i in 0..16 {
            o[i] = a[i] + b[i];
        }
        o
    }

    #[inline]
    fn fe_sub(a: &Fe, b: &Fe) -> Fe {
        let mut o = [0i64; 16];
        for i in 0..16 {
            o[i] = a[i] - b[i];
        }
        o
    }

    #[inline]
    fn fe_mul(a: &Fe, b: &Fe) -> Fe {
        let mut t = [0i64; 31];
        for i in 0..16 {
            for j in 0..16 {
                t[i + j] += a[i] * b[j];
            }
        }
        for i in 0..15 {
            t[i] += 38 * t[i + 16];
        }
        let mut o = [0i64; 16];
        o.copy_from_slice(&t[0..16]);
        car25519(&mut o);
        car25519(&mut o);
        o
    }

    #[inline]
    fn fe_inv(i: &Fe) -> Fe {
        let mut c = *i;
        for a in (0..=253).rev() {
            c = fe_mul(&c, &c);
            if a != 2 && a != 4 {
                c = fe_mul(&c, i);
            }
        }
        c
    }

    fn unpack25519(n: &[u8; 32]) -> Fe {
        let mut o = [0i64; 16];
        for i in 0..16 {
            o[i] = (n[2 * i] as i64) + ((n[2 * i + 1] as i64) << 8);
        }
        o[15] &= 0x7fff;
        o
    }

    fn pack25519(n: &Fe) -> [u8; 32] {
        let mut t = *n;
        car25519(&mut t);
        car25519(&mut t);
        car25519(&mut t);
        let mut m = [0i64; 16];
        for _ in 0..2 {
            m[0] = t[0] - 0xffed;
            for i in 1..15 {
                m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
                m[i - 1] &= 0xffff;
            }
            m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
            let b = (m[15] >> 16) & 1;
            m[14] &= 0xffff;
            cswap(&mut t, &mut m, 1 - b);
        }
        let mut o = [0u8; 32];
        for i in 0..16 {
            o[2 * i] = (t[i] & 0xff) as u8;
            o[2 * i + 1] = ((t[i] >> 8) & 0xff) as u8;
        }
        o
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub codec_id: u8,
    pub channels: u8,
    pub flags: u8,
    pub seq: u64,
}

/// Negotiated audio parameters carried securely inside the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeAudioConfig {
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_size: u16,
    pub codec_id: u8,
}

/// Handshake packet helpers (mutual challenge-response authentication).
pub mod handshake {
    use super::*;

    pub fn random_bytes_16() -> [u8; 16] {
        let mut buf = [0u8; 16];
        OsRng.fill_bytes(&mut buf);
        buf
    }

    pub fn random_nonce_prefix() -> [u8; 4] {
        let mut buf = [0u8; 4];
        OsRng.fill_bytes(&mut buf);
        buf[0] &= 0x7F;
        buf
    }

    /// Host -> Client: Hello(host_nonce)
    pub fn build_hello(host_nonce: &[u8; 16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(21);
        out.extend_from_slice(&PROTOCOL_MAGIC);
        out.push(PacketType::Hello as u8);
        out.extend_from_slice(host_nonce);
        out
    }

    pub fn parse_hello(packet: &[u8]) -> Result<[u8; 16], CryptoError> {
        if packet.len() != 21
            || packet[0..4] != PROTOCOL_MAGIC
            || packet[4] != PacketType::Hello as u8
        {
            return Err(CryptoError::MalformedPacket);
        }
        let mut host_nonce = [0u8; 16];
        host_nonce.copy_from_slice(&packet[5..21]);
        Ok(host_nonce)
    }

    /// Client -> Host: Challenge(host_nonce, salt, server_challenge, nonce_prefix)
    pub fn build_challenge(
        host_nonce: &[u8; 16],
        salt: &[u8; 16],
        server_challenge: &[u8; 16],
        nonce_prefix: &[u8; 4],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(57);
        out.extend_from_slice(&PROTOCOL_MAGIC);
        out.push(PacketType::Challenge as u8);
        out.extend_from_slice(host_nonce);
        out.extend_from_slice(salt);
        out.extend_from_slice(server_challenge);
        out.extend_from_slice(nonce_prefix);
        out
    }

    #[derive(Debug, Clone, Copy)]
    pub struct ChallengePacket {
        pub host_nonce: [u8; 16],
        pub salt: [u8; 16],
        pub server_challenge: [u8; 16],
        pub nonce_prefix: [u8; 4],
    }

    pub fn parse_challenge(packet: &[u8]) -> Result<ChallengePacket, CryptoError> {
        if packet.len() != 57
            || packet[0..4] != PROTOCOL_MAGIC
            || packet[4] != PacketType::Challenge as u8
        {
            return Err(CryptoError::MalformedPacket);
        }
        let mut host_nonce = [0u8; 16];
        let mut salt = [0u8; 16];
        let mut server_challenge = [0u8; 16];
        let mut nonce_prefix = [0u8; 4];
        host_nonce.copy_from_slice(&packet[5..21]);
        salt.copy_from_slice(&packet[21..37]);
        server_challenge.copy_from_slice(&packet[37..53]);
        nonce_prefix.copy_from_slice(&packet[53..57]);
        Ok(ChallengePacket {
            host_nonce,
            salt,
            server_challenge,
            nonce_prefix,
        })
    }

    /// Host -> Client: Authenticated proof of shared key + requested audio config.
    pub fn build_auth_response(
        key: &SessionKey,
        host_nonce: &[u8; 16],
        server_challenge: &[u8; 16],
        audio_cfg: HandshakeAudioConfig,
    ) -> Result<Vec<u8>, CryptoError> {
        let mut plaintext = [0u8; 24];
        plaintext[0..16].copy_from_slice(server_challenge);
        plaintext[16..20].copy_from_slice(&audio_cfg.sample_rate.to_le_bytes());
        plaintext[20] = audio_cfg.channels;
        plaintext[21..23].copy_from_slice(&audio_cfg.frame_size.to_le_bytes());
        plaintext[23] = audio_cfg.codec_id;

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0] = 0xA1;
        nonce_bytes[4..12].copy_from_slice(&host_nonce[0..8]);

        let mut aad = Vec::with_capacity(53);
        aad.extend_from_slice(b"VOICELINK-AUTH-REQ-V1");
        aad.extend_from_slice(host_nonce);
        aad.extend_from_slice(server_challenge);

        let ct = key
            .cipher()
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        let mut out = Vec::with_capacity(21 + ct.len());
        out.extend_from_slice(&PROTOCOL_MAGIC);
        out.push(PacketType::AuthResponse as u8);
        out.extend_from_slice(host_nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn verify_auth_response(
        key: &SessionKey,
        packet: &[u8],
        expected_host_nonce: &[u8; 16],
        expected_server_challenge: &[u8; 16],
    ) -> Result<HandshakeAudioConfig, CryptoError> {
        if packet.len() != 21 + 24 + AEAD_TAG_LEN
            || packet[0..4] != PROTOCOL_MAGIC
            || packet[4] != PacketType::AuthResponse as u8
        {
            return Err(CryptoError::MalformedPacket);
        }
        if &packet[5..21] != expected_host_nonce {
            return Err(CryptoError::DecryptFailed);
        }

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0] = 0xA1;
        nonce_bytes[4..12].copy_from_slice(&expected_host_nonce[0..8]);

        let mut aad = Vec::with_capacity(53);
        aad.extend_from_slice(b"VOICELINK-AUTH-REQ-V1");
        aad.extend_from_slice(expected_host_nonce);
        aad.extend_from_slice(expected_server_challenge);

        let pt = key
            .cipher()
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &packet[21..],
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::DecryptFailed)?;

        if pt.len() != 24 || &pt[0..16] != expected_server_challenge {
            return Err(CryptoError::DecryptFailed);
        }

        let sample_rate = u32::from_le_bytes(pt[16..20].try_into().unwrap());
        let channels = pt[20];
        let frame_size = u16::from_le_bytes(pt[21..23].try_into().unwrap());
        let codec_id = pt[23];

        Ok(HandshakeAudioConfig {
            sample_rate,
            channels,
            frame_size,
            codec_id,
        })
    }

    /// Client -> Host: Authenticated confirmation (completes mutual authentication).
    pub fn build_auth_ok(
        key: &SessionKey,
        host_nonce: &[u8; 16],
        server_challenge: &[u8; 16],
        nonce_prefix: &[u8; 4],
    ) -> Result<Vec<u8>, CryptoError> {
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0] = 0xA2;
        nonce_bytes[4..12].copy_from_slice(&server_challenge[0..8]);

        let mut aad = Vec::with_capacity(56);
        aad.extend_from_slice(b"VOICELINK-AUTH-OK-V1");
        aad.extend_from_slice(host_nonce);
        aad.extend_from_slice(server_challenge);
        aad.extend_from_slice(nonce_prefix);

        let ct = key
            .cipher()
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: host_nonce,
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptFailed)?;

        let mut out = Vec::with_capacity(5 + ct.len());
        out.extend_from_slice(&PROTOCOL_MAGIC);
        out.push(PacketType::AuthOk as u8);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn verify_auth_ok(
        key: &SessionKey,
        packet: &[u8],
        expected_host_nonce: &[u8; 16],
        expected_server_challenge: &[u8; 16],
        expected_nonce_prefix: &[u8; 4],
    ) -> Result<(), CryptoError> {
        if packet.len() != 5 + 16 + AEAD_TAG_LEN
            || packet[0..4] != PROTOCOL_MAGIC
            || packet[4] != PacketType::AuthOk as u8
        {
            return Err(CryptoError::MalformedPacket);
        }

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[0] = 0xA2;
        nonce_bytes[4..12].copy_from_slice(&expected_server_challenge[0..8]);

        let mut aad = Vec::with_capacity(56);
        aad.extend_from_slice(b"VOICELINK-AUTH-OK-V1");
        aad.extend_from_slice(expected_host_nonce);
        aad.extend_from_slice(expected_server_challenge);
        aad.extend_from_slice(expected_nonce_prefix);

        let pt = key
            .cipher()
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &packet[5..],
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::DecryptFailed)?;

        if pt.as_slice() != expected_host_nonce {
            return Err(CryptoError::DecryptFailed);
        }
        Ok(())
    }

    /// Client -> Host: Explicit rejection notification.
    pub fn build_auth_reject(host_nonce: &[u8; 16], reason: AuthRejectReason) -> Vec<u8> {
        let mut out = Vec::with_capacity(22);
        out.extend_from_slice(&PROTOCOL_MAGIC);
        out.push(PacketType::AuthReject as u8);
        out.extend_from_slice(host_nonce);
        out.push(reason as u8);
        out
    }

    pub fn parse_auth_reject(packet: &[u8]) -> Result<([u8; 16], AuthRejectReason), CryptoError> {
        if packet.len() != 22
            || packet[0..4] != PROTOCOL_MAGIC
            || packet[4] != PacketType::AuthReject as u8
        {
            return Err(CryptoError::MalformedPacket);
        }
        let mut host_nonce = [0u8; 16];
        host_nonce.copy_from_slice(&packet[5..21]);
        Ok((host_nonce, AuthRejectReason::from_u8(packet[21])))
    }
}

/// 128-packet sliding anti-replay window (RFC 6479 / WireGuard style).
#[derive(Debug, Default, Clone)]
pub struct ReplayWindow {
    initialized: bool,
    highest_seq: u64,
    bitmap: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayCheck {
    Accept,
    Duplicate,
    TooOld,
}

impl ReplayWindow {
    pub const WINDOW_SIZE: u64 = 128;

    pub fn new() -> Self {
        Self::default()
    }

    /// Read-only pre-check before AEAD verification.
    pub fn check(&self, seq: u64) -> ReplayCheck {
        if !self.initialized {
            return ReplayCheck::Accept;
        }
        if seq > self.highest_seq {
            return ReplayCheck::Accept;
        }
        let diff = self.highest_seq - seq;
        if diff >= Self::WINDOW_SIZE {
            return ReplayCheck::TooOld;
        }
        if (self.bitmap >> diff) & 1 == 1 {
            return ReplayCheck::Duplicate;
        }
        ReplayCheck::Accept
    }

    /// Commit sequence number ONLY after AEAD authentication succeeds.
    pub fn commit(&mut self, seq: u64) {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.bitmap = 1;
            return;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            if shift >= Self::WINDOW_SIZE {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seq = seq;
        } else {
            let diff = self.highest_seq - seq;
            if diff < Self::WINDOW_SIZE {
                self.bitmap |= 1u128 << diff;
            }
        }
    }
}

/// 1024-packet sliding anti-replay window for high-FPS 1440p video chunk streams.
/// Tolerates multi-frame UDP packet reordering while strictly blocking replay attacks.
#[derive(Debug, Default, Clone)]
pub struct WideReplayWindow {
    initialized: bool,
    highest_seq: u64,
    words: [u64; 16], // 16 * 64 = 1024 bits
}

impl WideReplayWindow {
    pub const WINDOW_SIZE: u64 = 1024;

    pub fn new() -> Self {
        Self::default()
    }

    /// Read-only pre-check before AEAD verification.
    pub fn check(&self, seq: u64) -> ReplayCheck {
        if !self.initialized || seq > self.highest_seq {
            return ReplayCheck::Accept;
        }
        let diff = self.highest_seq - seq;
        if diff >= Self::WINDOW_SIZE {
            return ReplayCheck::TooOld;
        }
        let word = (diff / 64) as usize;
        let bit = diff % 64;
        if (self.words[word] >> bit) & 1 == 1 {
            ReplayCheck::Duplicate
        } else {
            ReplayCheck::Accept
        }
    }

    /// Commit sequence number ONLY after AEAD authentication succeeds.
    pub fn commit(&mut self, seq: u64) {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.words = [0; 16];
            self.words[0] = 1;
            return;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            if shift >= Self::WINDOW_SIZE {
                self.words = [0; 16];
                self.words[0] = 1;
            } else {
                let word_shift = (shift / 64) as usize;
                let bit_shift = (shift % 64) as u32;
                let mut next = [0u64; 16];
                for (dst, slot) in next.iter_mut().enumerate().skip(word_shift) {
                    let src = dst - word_shift;
                    let mut val = self.words[src] << bit_shift;
                    if bit_shift > 0 && src > 0 {
                        val |= self.words[src - 1] >> (64 - bit_shift);
                    }
                    *slot = val;
                }
                next[0] |= 1;
                self.words = next;
            }
            self.highest_seq = seq;
        } else {
            let diff = self.highest_seq - seq;
            if diff < Self::WINDOW_SIZE {
                let word = (diff / 64) as usize;
                let bit = diff % 64;
                self.words[word] |= 1u64 << bit;
            }
        }
    }
}

/// Per-IP authentication rate limiter to mitigate online password guessing.
/// Bounded to `max_entries` while strictly preserving active lockouts under spoofed-IP floods.
#[derive(Debug)]
pub struct AuthRateLimiter {
    entries: HashMap<IpAddr, RateLimitEntry>,
    max_failures: u32,
    window: Duration,
    lockout: Duration,
    max_entries: usize,
}

#[derive(Debug, Clone)]
struct RateLimitEntry {
    failures: u32,
    first_failure: Instant,
    locked_until: Option<Instant>,
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new(5, Duration::from_secs(60), Duration::from_secs(30))
    }
}

impl AuthRateLimiter {
    pub fn new(max_failures: u32, window: Duration, lockout: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_failures,
            window,
            lockout,
            max_entries: 256,
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, e| {
            e.locked_until.map(|u| now < u).unwrap_or(false)
                || now.duration_since(e.first_failure) <= self.window
        });
    }

    /// Returns `true` if the IP is allowed to attempt authentication.
    pub fn is_allowed(&mut self, ip: IpAddr) -> bool {
        let now = Instant::now();
        if let Some(entry) = self.entries.get_mut(&ip) {
            if let Some(until) = entry.locked_until {
                if now < until {
                    return false;
                }
                entry.locked_until = None;
                entry.failures = 0;
                entry.first_failure = now;
            } else if now.duration_since(entry.first_failure) > self.window {
                entry.failures = 0;
                entry.first_failure = now;
            }
            return true;
        }

        // Fail-closed for unknown IPs if table is completely saturated with active lockouts
        if self.entries.len() >= self.max_entries {
            self.prune_expired(now);
            let all_locked = self.entries.len() >= self.max_entries
                && self
                    .entries
                    .values()
                    .all(|e| e.locked_until.map(|u| now < u).unwrap_or(false));
            if all_locked {
                return false;
            }
        }
        true
    }

    /// Record a failed authentication attempt from `ip`.
    /// Returns `true` if this failure triggered a lockout.
    pub fn record_failure(&mut self, ip: IpAddr) -> bool {
        let now = Instant::now();
        // Bound memory against spoofed source IP floods without ever clearing active lockouts
        if self.entries.len() >= self.max_entries && !self.entries.contains_key(&ip) {
            self.prune_expired(now);
            if self.entries.len() >= self.max_entries {
                // Evict only the oldest *unlocked* entry; never evict active lockouts
                let oldest_unlocked = self
                    .entries
                    .iter()
                    .filter(|(_, e)| !e.locked_until.map(|u| now < u).unwrap_or(false))
                    .min_by_key(|(_, e)| e.first_failure)
                    .map(|(&k, _)| k);
                if let Some(victim) = oldest_unlocked {
                    self.entries.remove(&victim);
                } else {
                    // All slots hold active lockouts; fail-closed without touching them
                    return true;
                }
            }
        }

        let entry = self.entries.entry(ip).or_insert(RateLimitEntry {
            failures: 0,
            first_failure: now,
            locked_until: None,
        });

        if now.duration_since(entry.first_failure) > self.window {
            entry.failures = 0;
            entry.first_failure = now;
        }

        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= self.max_failures {
            entry.locked_until = Some(now + self.lockout);
            true
        } else {
            false
        }
    }

    pub fn record_success(&mut self, ip: IpAddr) {
        self.entries.remove(&ip);
    }
}

/// Generate a high-entropy, easy-to-type cryptographically random passphrase (~110+ bits).
pub fn generate_passphrase() -> String {
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut out = String::with_capacity(24);
    for group in 0..4 {
        if group > 0 {
            out.push('-');
        }
        for _ in 0..5 {
            // Rejection sampling to avoid modulo bias
            let bound = (256 / ALPHABET.len()) * ALPHABET.len();
            let mut b = [0u8; 1];
            loop {
                OsRng.fill_bytes(&mut b);
                if (b[0] as usize) < bound {
                    out.push(ALPHABET[(b[0] as usize) % ALPHABET.len()] as char);
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn handshake_and_audio_roundtrip() {
        let salt = handshake::random_bytes_16();
        let host_nonce = handshake::random_bytes_16();
        let server_challenge = handshake::random_bytes_16();
        let prefix = handshake::random_nonce_prefix();

        let host_key = SessionKey::derive("CorrectHorseBatteryStaple!", &salt).unwrap();
        let client_key = SessionKey::derive("CorrectHorseBatteryStaple!", &salt).unwrap();
        let wrong_key = SessionKey::derive("WrongPassword123", &salt).unwrap();

        assert_eq!(host_key.fingerprint(), client_key.fingerprint());

        let cfg = HandshakeAudioConfig {
            sample_rate: 48000,
            channels: 1,
            frame_size: 128,
            codec_id: 0,
        };

        let auth_req =
            handshake::build_auth_response(&host_key, &host_nonce, &server_challenge, cfg).unwrap();

        // Wrong key must fail authentication immediately
        assert!(handshake::verify_auth_response(
            &wrong_key,
            &auth_req,
            &host_nonce,
            &server_challenge
        )
        .is_err());

        // Correct key succeeds and recovers config
        let parsed_cfg =
            handshake::verify_auth_response(&client_key, &auth_req, &host_nonce, &server_challenge)
                .unwrap();
        assert_eq!(parsed_cfg, cfg);

        // Mutual AuthOk verification
        let auth_ok =
            handshake::build_auth_ok(&client_key, &host_nonce, &server_challenge, &prefix).unwrap();
        handshake::verify_auth_ok(&host_key, &auth_ok, &host_nonce, &server_challenge, &prefix)
            .unwrap();

        // Audio encryption + decryption + tamper resistance
        let sender = SessionCipher::new(host_key, prefix);
        let receiver = SessionCipher::new(client_key, prefix);

        let pcm = vec![0x42u8; 256];
        let mut wire = Vec::new();
        sender.encrypt_audio(7, 0, 1, 0, &pcm, &mut wire).unwrap();

        let (hdr, decrypted) = receiver.decrypt_audio(&wire).unwrap();
        assert_eq!(hdr.seq, 7);
        assert_eq!(decrypted, pcm);

        // Flip 1 bit in authenticated header -> must fail
        let mut tampered = wire.clone();
        tampered[5] ^= 0x01;
        assert!(receiver.decrypt_audio(&tampered).is_err());
    }

    #[test]
    fn sliding_replay_window_semantics() {
        let mut win = ReplayWindow::new();
        assert_eq!(win.check(10), ReplayCheck::Accept);
        win.commit(10);
        assert_eq!(win.check(10), ReplayCheck::Duplicate);

        // Out-of-order within window
        assert_eq!(win.check(5), ReplayCheck::Accept);
        win.commit(5);
        assert_eq!(win.check(5), ReplayCheck::Duplicate);

        // Advance window far forward
        assert_eq!(win.check(200), ReplayCheck::Accept);
        win.commit(200);
        assert_eq!(win.check(50), ReplayCheck::TooOld);
        assert_eq!(win.check(199), ReplayCheck::Accept);
    }

    #[test]
    fn rate_limiter_blocks_after_threshold() {
        let mut rl = AuthRateLimiter::new(3, Duration::from_secs(60), Duration::from_secs(30));
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        assert!(rl.is_allowed(ip));
        assert!(!rl.record_failure(ip));
        assert!(!rl.record_failure(ip));
        assert!(rl.record_failure(ip)); // 3rd failure triggers lockout
        assert!(!rl.is_allowed(ip));
    }

    #[test]
    fn rate_limiter_preserves_lockouts_under_spoofed_ip_flood() {
        let mut rl = AuthRateLimiter::new(2, Duration::from_secs(60), Duration::from_secs(30));
        let attacker = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert!(!rl.record_failure(attacker));
        assert!(rl.record_failure(attacker));
        assert!(!rl.is_allowed(attacker));

        // Flood with 400 distinct spoofed source IPs
        for i in 0..400u16 {
            let spoof = IpAddr::V4(Ipv4Addr::new(198, 51, (i / 256) as u8, (i % 256) as u8));
            let _ = rl.record_failure(spoof);
        }

        // Attacker lockout MUST still be intact
        assert!(!rl.is_allowed(attacker));
    }

    #[test]
    fn session_subkey_is_unique_per_handshake_transcript() {
        let salt = handshake::random_bytes_16();
        let master = SessionKey::derive("SharedSecretPassphrase", &salt).unwrap();

        let h1 = handshake::random_bytes_16();
        let c1 = handshake::random_bytes_16();
        let p1 = handshake::random_nonce_prefix();

        let h2 = handshake::random_bytes_16();
        let c2 = handshake::random_bytes_16();
        let p2 = handshake::random_nonce_prefix();

        let sk1_a = master.derive_session_subkey(&h1, &c1, &p1).unwrap();
        let sk1_b = master.derive_session_subkey(&h1, &c1, &p1).unwrap();
        let sk2 = master.derive_session_subkey(&h2, &c2, &p2).unwrap();

        assert_eq!(sk1_a.fingerprint(), sk1_b.fingerprint());
        assert_ne!(sk1_a.bytes.as_ref(), sk2.bytes.as_ref());

        // Zero-allocation decrypt_audio_into roundtrip
        let tx = SessionCipher::new(sk1_a, p1);
        let rx = SessionCipher::new(sk1_b, p1);
        let mut wire = Vec::new();
        let mut plain = Vec::new();
        tx.encrypt_audio(42, 1, 1, 0, b"hello opus", &mut wire)
            .unwrap();
        let hdr = rx.decrypt_audio_into(&wire, &mut plain).unwrap();
        assert_eq!(hdr.seq, 42);
        assert_eq!(plain, b"hello opus");
    }

    #[test]
    fn rfc7748_x25519_official_test_vectors_and_pfs() {
        fn decode_hex_32(hex: &str) -> [u8; 32] {
            let mut out = [0u8; 32];
            for i in 0..32 {
                out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
            }
            out
        }

        // RFC 7748 Section 5.2 Test Vector 1
        let s1 = decode_hex_32("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4");
        let u1 = decode_hex_32("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c");
        let exp1 =
            decode_hex_32("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552");
        assert_eq!(x25519::scalar_mult(&s1, &u1), exp1);

        // RFC 7748 Section 6.1 Alice / Bob Diffie-Hellman Test Vector
        let alice_priv =
            decode_hex_32("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let alice_pub_exp =
            decode_hex_32("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let bob_priv =
            decode_hex_32("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        let bob_pub_exp =
            decode_hex_32("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let shared_exp =
            decode_hex_32("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");

        assert_eq!(x25519::basepoint_mult(&alice_priv), alice_pub_exp);
        assert_eq!(x25519::basepoint_mult(&bob_priv), bob_pub_exp);
        assert_eq!(x25519::scalar_mult(&alice_priv, &bob_pub_exp), shared_exp);
        assert_eq!(x25519::scalar_mult(&bob_priv, &alice_pub_exp), shared_exp);

        // Low-order all-zero point must be rejected
        let (eph_a, pub_a) = x25519::EphemeralSecret::generate();
        let (eph_b, pub_b) = x25519::EphemeralSecret::generate();
        assert!(eph_a.diffie_hellman(&[0u8; 32]).is_err());

        let sh_a = eph_a.diffie_hellman(&pub_b).unwrap();
        let sh_b = eph_b.diffie_hellman(&pub_a).unwrap();
        assert_eq!(sh_a.as_ref(), sh_b.as_ref());

        let salt = handshake::random_bytes_16();
        let base = SessionKey::derive("RoomSecret1234", &salt).unwrap();
        let (aud_a, vid_a) = base.derive_pfs_subkeys(&sh_a, &pub_a, &pub_b).unwrap();
        let (aud_b, vid_b) = base.derive_pfs_subkeys(&sh_b, &pub_a, &pub_b).unwrap();
        assert_eq!(aud_a.fingerprint(), aud_b.fingerprint());
        assert_eq!(vid_a.fingerprint(), vid_b.fingerprint());
        assert_ne!(aud_a.fingerprint(), vid_a.fingerprint());
    }

    #[test]
    fn video_subkey_zero_alloc_roundtrip_and_wide_replay() {
        let salt = handshake::random_bytes_16();
        let prefix = handshake::random_nonce_prefix();
        let stream_key = SessionKey::derive("EncryptedScreenShare!", &salt).unwrap();
        let vid_key_tx = stream_key.derive_video_subkey(&prefix).unwrap();
        let vid_key_rx = stream_key.derive_video_subkey(&prefix).unwrap();
        assert_ne!(stream_key.fingerprint(), vid_key_tx.fingerprint());

        let tx = SessionCipher::new(vid_key_tx, prefix);
        let rx = SessionCipher::new(vid_key_rx, prefix);

        let mut wire = Vec::new();
        let mut plain = Vec::new();
        let chunk = vec![0xA5u8; 1160];
        tx.encrypt_video_into(99, &chunk, &mut wire).unwrap();
        assert_eq!(SessionCipher::peek_video_seq(&wire).unwrap(), 99);
        let seq = rx.decrypt_video_into(&wire, &mut plain).unwrap();
        assert_eq!(seq, 99);
        assert_eq!(plain, chunk);

        // Tampering with header seq or ciphertext must fail authentication
        let mut tampered = wire.clone();
        tampered[5] ^= 0x01;
        assert!(rx.decrypt_video_into(&tampered, &mut plain).is_err());

        // 1024-packet wide replay window tolerates 800-packet reorder but rejects duplicates & >1024 old
        let mut win = WideReplayWindow::new();
        assert_eq!(win.check(1000), ReplayCheck::Accept);
        win.commit(1000);
        assert_eq!(win.check(1000), ReplayCheck::Duplicate);
        assert_eq!(win.check(200), ReplayCheck::Accept);
        win.commit(200);
        assert_eq!(win.check(200), ReplayCheck::Duplicate);
        win.commit(1500);
        assert_eq!(win.check(400), ReplayCheck::TooOld);
        assert_eq!(win.check(600), ReplayCheck::Accept);
    }

    #[test]
    fn camera_subkey_domain_separation_and_pfs_roundtrip() {
        let salt = handshake::random_bytes_16();
        let prefix = handshake::random_nonce_prefix();
        let stream_key = SessionKey::derive("SharpCameraE2EE!", &salt).unwrap();
        let vid_key = stream_key.derive_video_subkey(&prefix).unwrap();
        let cam_key = stream_key.derive_camera_subkey(&prefix).unwrap();
        assert_ne!(cam_key.fingerprint(), stream_key.fingerprint());
        assert_ne!(cam_key.fingerprint(), vid_key.fingerprint());

        let (ea, pa) = x25519::EphemeralSecret::generate();
        let (eb, pb) = x25519::EphemeralSecret::generate();
        let sa = ea.diffie_hellman(&pb).unwrap();
        let sb = eb.diffie_hellman(&pa).unwrap();
        let pfs_cam_a = stream_key.derive_pfs_camera_subkey(&sa, &pa, &pb).unwrap();
        let pfs_cam_b = stream_key.derive_pfs_camera_subkey(&sb, &pa, &pb).unwrap();
        assert_eq!(pfs_cam_a.fingerprint(), pfs_cam_b.fingerprint());
        assert_ne!(pfs_cam_a.fingerprint(), cam_key.fingerprint());

        let tx = SessionCipher::new(pfs_cam_a, prefix);
        let rx = SessionCipher::new(pfs_cam_b, prefix);
        let mut wire = Vec::new();
        let mut plain = Vec::new();
        let payload = vec![0x7Du8; 1100];
        tx.encrypt_camera_into(12, &payload, &mut wire).unwrap();
        assert_eq!(SessionCipher::peek_camera_seq(&wire).unwrap(), 12);
        assert_eq!(rx.decrypt_camera_into(&wire, &mut plain).unwrap(), 12);
        assert_eq!(plain, payload);

        // Cross-domain rejection: camera packet must fail video decryption
        assert!(rx.decrypt_video_into(&wire, &mut plain).is_err());
    }
}
