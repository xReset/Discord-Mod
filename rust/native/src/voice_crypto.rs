//! Discord Voice Gateway v8 transport cryptography (`_rtpsize` AEAD modes),
//! RTP header framing, and 74-byte UDP IP Discovery packet build/parse.

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce as AesNonce,
};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use std::net::Ipv4Addr;

pub const MODE_AES256_GCM: &str = "aead_aes256_gcm_rtpsize";
pub const MODE_XCHACHA20: &str = "aead_xchacha20_poly1305_rtpsize";
pub const OPUS_PAYLOAD_TYPE: u8 = 0x78; // 120
pub const H264_PAYLOAD_TYPE: u8 = 101;
pub const H264_RTX_PAYLOAD_TYPE: u8 = 102;
pub const VP8_PAYLOAD_TYPE: u8 = 103;
pub const VP8_RTX_PAYLOAD_TYPE: u8 = 104;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionMode {
    Aes256GcmRtpsize,
    XChaCha20Poly1305Rtpsize,
}

impl EncryptionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Aes256GcmRtpsize => MODE_AES256_GCM,
            Self::XChaCha20Poly1305Rtpsize => MODE_XCHACHA20,
        }
    }

    pub fn from_str(mode: &str) -> Option<Self> {
        match mode {
            MODE_AES256_GCM => Some(Self::Aes256GcmRtpsize),
            MODE_XCHACHA20 => Some(Self::XChaCha20Poly1305Rtpsize),
            _ => None,
        }
    }

    /// Pick the best supported mode offered by Discord's Voice Op 2 Ready payload.
    pub fn negotiate(offered: &[String]) -> Option<Self> {
        if offered.iter().any(|m| m == MODE_AES256_GCM) {
            Some(Self::Aes256GcmRtpsize)
        } else if offered.iter().any(|m| m == MODE_XCHACHA20) {
            Some(Self::XChaCha20Poly1305Rtpsize)
        } else {
            None
        }
    }
}

pub enum VoiceCipher {
    Aes256Gcm(Box<Aes256Gcm>),
    XChaCha20(Box<XChaCha20Poly1305>),
}

impl VoiceCipher {
    pub fn new(mode: EncryptionMode, secret_key: &[u8; 32]) -> Self {
        match mode {
            EncryptionMode::Aes256GcmRtpsize => {
                Self::Aes256Gcm(Box::new(Aes256Gcm::new(secret_key.into())))
            }
            EncryptionMode::XChaCha20Poly1305Rtpsize => {
                Self::XChaCha20(Box::new(XChaCha20Poly1305::new(secret_key.into())))
            }
        }
    }

    /// Encrypt an outbound RTP audio packet using `_rtpsize` AEAD framing:
    /// `[12B RTP header (AAD)] [ciphertext + 16B tag] [4B BE nonce counter]`.
    pub fn encrypt_rtp(
        &self,
        seq: u16,
        timestamp: u32,
        ssrc: u32,
        plaintext_payload: &[u8],
        nonce_counter: u32,
    ) -> Result<Vec<u8>, String> {
        self.encrypt_rtp_custom(
            OPUS_PAYLOAD_TYPE,
            false,
            seq,
            timestamp,
            ssrc,
            plaintext_payload,
            nonce_counter,
        )
    }

    /// Encrypt an outbound RTP packet with arbitrary payload type and marker bit (audio, H.264/VP8 video, RTX).
    #[allow(clippy::too_many_arguments)]
    pub fn encrypt_rtp_custom(
        &self,
        payload_type: u8,
        marker: bool,
        seq: u16,
        timestamp: u32,
        ssrc: u32,
        plaintext_payload: &[u8],
        nonce_counter: u32,
    ) -> Result<Vec<u8>, String> {
        let header = build_rtp_header_custom(payload_type, marker, seq, timestamp, ssrc);
        let nonce_be = nonce_counter.to_be_bytes();
        let payload = Payload {
            msg: plaintext_payload,
            aad: &header,
        };
        let ciphertext = match self {
            Self::Aes256Gcm(c) => {
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(&nonce_be);
                c.encrypt(AesNonce::from_slice(&nonce), payload)
                    .map_err(|_| "AES-256-GCM encrypt failed".to_string())?
            }
            Self::XChaCha20(c) => {
                let mut nonce = [0u8; 24];
                nonce[..4].copy_from_slice(&nonce_be);
                c.encrypt(XNonce::from_slice(&nonce), payload)
                    .map_err(|_| "XChaCha20-Poly1305 encrypt failed".to_string())?
            }
        };
        let mut out = Vec::with_capacity(header.len() + ciphertext.len() + 4);
        out.extend_from_slice(&header);
        out.extend_from_slice(&ciphertext);
        out.extend_from_slice(&nonce_be);
        Ok(out)
    }

    /// Decrypt an inbound UDP voice packet using `_rtpsize` AEAD rules (RFC 7714 §8.2):
    /// - AAD = 12 + 4*CC + (4 if X bit set)
    /// - Trailing 4 bytes = BE nonce suffix (padded with trailing zeros)
    /// - Strips encrypted RTP extension body (`4 * ext_words`) and RTP padding (`P` bit)
    pub fn decrypt_rtp(&self, packet: &[u8]) -> Result<DecryptedRtp, String> {
        if packet.len() < 12 + 16 + 4 {
            return Err("packet too short".into());
        }
        let b0 = packet[0];
        let version = b0 >> 6;
        if version != 2 {
            return Err("not RTP v2".into());
        }
        let marker = (packet[1] & 0x80) != 0;
        let payload_type = packet[1] & 0x7F;
        // Skip RTCP packets (payload types 200..=207, i.e. 72..=79 after 0x7F mask).
        if (72..=79).contains(&payload_type) {
            return Err("rtcp".into());
        }

        let has_padding = (b0 & 0x20) != 0;
        let has_extension = (b0 & 0x10) != 0;
        let csrc_count = (b0 & 0x0F) as usize;
        let aad_len = 12 + csrc_count * 4 + if has_extension { 4 } else { 0 };
        if packet.len() < aad_len + 16 + 4 {
            return Err("packet shorter than aad + tag + nonce".into());
        }

        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);

        let ext_words = if has_extension {
            let ext_off = 12 + csrc_count * 4;
            u16::from_be_bytes([packet[ext_off + 2], packet[ext_off + 3]]) as usize
        } else {
            0
        };

        let aad = &packet[..aad_len];
        let ciphertext = &packet[aad_len..packet.len() - 4];
        let nonce_suffix = &packet[packet.len() - 4..];

        let enc_payload = Payload {
            msg: ciphertext,
            aad,
        };
        let mut plaintext = match self {
            Self::Aes256Gcm(c) => {
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(nonce_suffix);
                c.decrypt(AesNonce::from_slice(&nonce), enc_payload)
                    .map_err(|_| "AES-256-GCM decrypt failed".to_string())?
            }
            Self::XChaCha20(c) => {
                let mut nonce = [0u8; 24];
                nonce[..4].copy_from_slice(nonce_suffix);
                c.decrypt(XNonce::from_slice(&nonce), enc_payload)
                    .map_err(|_| "XChaCha20-Poly1305 decrypt failed".to_string())?
            }
        };

        // Strip trailing RTP padding first if P bit is set.
        if has_padding {
            let Some(&pad_len) = plaintext.last() else {
                return Err("empty padded payload".into());
            };
            let pad = pad_len as usize;
            if pad == 0 || pad > plaintext.len() {
                return Err("invalid RTP padding".into());
            }
            plaintext.truncate(plaintext.len() - pad);
        }

        // Strip encrypted RTP header extension body (`4 * ext_words` bytes) if X bit is set.
        let ext_bytes = ext_words * 4;
        if ext_bytes > plaintext.len() {
            return Err("invalid RTP extension length".into());
        }
        if ext_bytes > 0 {
            plaintext.drain(..ext_bytes);
        }

        Ok(DecryptedRtp {
            payload_type,
            marker,
            seq,
            timestamp,
            ssrc,
            payload: plaintext,
        })
    }

    /// Decrypt an inbound RTCP packet encrypted with Discord's `_rtpsize` AEAD framing:
    /// `[8B RTCP header (AAD)] [ciphertext + 16B tag] [4B BE nonce counter]`.
    pub fn decrypt_rtcp(&self, packet: &[u8]) -> Result<Vec<u8>, String> {
        if packet.len() < 8 + 16 + 4 {
            return Err("rtcp too short".into());
        }
        let version = packet[0] >> 6;
        let pt = packet[1];
        if version != 2 || !(200..=207).contains(&pt) {
            return Err("not rtcp".into());
        }
        let aad = &packet[..8];
        let ciphertext = &packet[8..packet.len() - 4];
        let nonce_suffix = &packet[packet.len() - 4..];
        let enc_payload = Payload {
            msg: ciphertext,
            aad,
        };
        let body = match self {
            Self::Aes256Gcm(c) => {
                let mut nonce = [0u8; 12];
                nonce[..4].copy_from_slice(nonce_suffix);
                c.decrypt(AesNonce::from_slice(&nonce), enc_payload)
                    .map_err(|_| "AES-256-GCM rtcp decrypt failed".to_string())?
            }
            Self::XChaCha20(c) => {
                let mut nonce = [0u8; 24];
                nonce[..4].copy_from_slice(nonce_suffix);
                c.decrypt(XNonce::from_slice(&nonce), enc_payload)
                    .map_err(|_| "XChaCha20-Poly1305 rtcp decrypt failed".to_string())?
            }
        };
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(aad);
        out.extend_from_slice(&body);
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecryptedRtp {
    pub payload_type: u8,
    pub marker: bool,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

/// Build a 12-byte standard RTP v2 Opus header (no CSRC, no extension).
#[allow(dead_code)]
pub fn build_rtp_header(seq: u16, timestamp: u32, ssrc: u32) -> [u8; 12] {
    build_rtp_header_custom(OPUS_PAYLOAD_TYPE, false, seq, timestamp, ssrc)
}

/// Build a 12-byte standard RTP v2 header with custom payload type and marker bit.
pub fn build_rtp_header_custom(
    payload_type: u8,
    marker: bool,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0] = 0x80; // V=2, P=0, X=0, CC=0
    h[1] = (payload_type & 0x7F) | if marker { 0x80 } else { 0 };
    h[2..4].copy_from_slice(&seq.to_be_bytes());
    h[4..8].copy_from_slice(&timestamp.to_be_bytes());
    h[8..12].copy_from_slice(&ssrc.to_be_bytes());
    h
}

/// Build Discord's 74-byte UDP IP Discovery request packet.
pub fn build_ip_discovery_packet(ssrc: u32) -> [u8; 74] {
    let mut pkt = [0u8; 74];
    pkt[0..2].copy_from_slice(&1u16.to_be_bytes()); // Type = 0x0001 (request)
    pkt[2..4].copy_from_slice(&70u16.to_be_bytes()); // Length = 70
    pkt[4..8].copy_from_slice(&ssrc.to_be_bytes());
    pkt
}

/// Parse Discord's 74-byte UDP IP Discovery response into `(external_ip, external_port)`.
pub fn parse_ip_discovery_response(pkt: &[u8]) -> Result<(String, u16), String> {
    if pkt.len() < 74 {
        return Err("IP discovery response too short".into());
    }
    let kind = u16::from_be_bytes([pkt[0], pkt[1]]);
    if kind != 2 {
        return Err(format!("unexpected IP discovery type {kind}"));
    }
    let ip_field = &pkt[8..72];
    let nul = ip_field
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(ip_field.len());
    let ip = std::str::from_utf8(&ip_field[..nul])
        .map_err(|_| "invalid UTF-8 IP in discovery response".to_string())?
        .trim()
        .to_string();
    if ip.parse::<Ipv4Addr>().is_err() && ip.is_empty() {
        return Err("empty IP in discovery response".into());
    }
    let port = u16::from_be_bytes([pkt[72], pkt[73]]);
    Ok((ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_both_aead_rtpsize_modes() {
        let key = [0x42u8; 32];
        let opus = b"\xF8\xFF\xFE\x11\x22\x33\x44";
        for mode in [
            EncryptionMode::Aes256GcmRtpsize,
            EncryptionMode::XChaCha20Poly1305Rtpsize,
        ] {
            let cipher = VoiceCipher::new(mode, &key);
            let wire = cipher.encrypt_rtp(7, 960, 123456, opus, 99).unwrap();
            let dec = cipher.decrypt_rtp(&wire).unwrap();
            assert_eq!(dec.seq, 7);
            assert_eq!(dec.timestamp, 960);
            assert_eq!(dec.ssrc, 123456);
            assert_eq!(dec.payload, opus);
        }
    }

    #[test]
    fn decrypt_strips_rtp_extension_and_padding() {
        let key = [0x99u8; 32];
        let cipher = VoiceCipher::new(EncryptionMode::XChaCha20Poly1305Rtpsize, &key);
        // Header with P=1, X=1, CC=0 => AAD = 12 + 4 = 16 bytes; ext_words = 1 (4 bytes encrypted)
        let mut aad = vec![0u8; 16];
        aad[0] = 0x80 | 0x20 | 0x10;
        aad[1] = OPUS_PAYLOAD_TYPE;
        aad[2..4].copy_from_slice(&42u16.to_be_bytes());
        aad[4..8].copy_from_slice(&1920u32.to_be_bytes());
        aad[8..12].copy_from_slice(&5555u32.to_be_bytes());
        aad[12..14].copy_from_slice(&0xBEDEu16.to_be_bytes());
        aad[14..16].copy_from_slice(&1u16.to_be_bytes()); // 1 x 32-bit word extension body

        // Encrypted body = 4 bytes ext + 3 bytes opus + 2 bytes padding ([0x00, 0x02])
        let mut body = vec![0xAA, 0xBB, 0xCC, 0xDD];
        body.extend_from_slice(&[0x10, 0x20, 0x30]);
        body.extend_from_slice(&[0x00, 0x02]);

        let nonce_be = 7u32.to_be_bytes();
        let mut nonce = [0u8; 24];
        nonce[..4].copy_from_slice(&nonce_be);
        let ct = XChaCha20Poly1305::new((&key).into())
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &body,
                    aad: &aad,
                },
            )
            .unwrap();
        let mut wire = aad;
        wire.extend_from_slice(&ct);
        wire.extend_from_slice(&nonce_be);

        let dec = cipher.decrypt_rtp(&wire).unwrap();
        assert_eq!(dec.ssrc, 5555);
        assert_eq!(dec.payload, vec![0x10, 0x20, 0x30]);
    }

    #[test]
    fn ip_discovery_round_trip() {
        let req = build_ip_discovery_packet(0x0102_0304);
        assert_eq!(req.len(), 74);
        assert_eq!(&req[0..4], &[0, 1, 0, 70]);
        assert_eq!(&req[4..8], &[1, 2, 3, 4]);

        let mut resp = [0u8; 74];
        resp[0..2].copy_from_slice(&2u16.to_be_bytes());
        resp[2..4].copy_from_slice(&70u16.to_be_bytes());
        resp[8..19].copy_from_slice(b"203.0.113.5");
        resp[72..74].copy_from_slice(&51234u16.to_be_bytes());
        let (ip, port) = parse_ip_discovery_response(&resp).unwrap();
        assert_eq!(ip, "203.0.113.5");
        assert_eq!(port, 51234);
    }

    #[test]
    fn negotiates_preferred_rtpsize_mode() {
        assert_eq!(
            EncryptionMode::negotiate(&[MODE_XCHACHA20.into(), MODE_AES256_GCM.into()]),
            Some(EncryptionMode::Aes256GcmRtpsize)
        );
        assert_eq!(
            EncryptionMode::negotiate(&[MODE_XCHACHA20.into()]),
            Some(EncryptionMode::XChaCha20Poly1305Rtpsize)
        );
        assert_eq!(
            EncryptionMode::negotiate(&["xsalsa20_poly1305".into()]),
            None
        );
    }
}
