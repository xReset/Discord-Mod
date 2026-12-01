//! H.264 Annex-B Access Unit splitting, RFC 6184 RTP packetization/depacketization,
//! RFC 4588 RTX retransmission cache, and RFC 4585 RTCP NACK/PLI feedback parsing.

/// Conservative RTP payload MTU leaving headroom for IP (20B) + UDP (8B) + RTP (12B) +
/// AEAD tag (16B) + nonce (4B) + VPN/PPPoE overhead.
pub const VIDEO_RTP_MAX_PAYLOAD: usize = 1180;

/// RTP clock rate for H.264/VP8 video per RFC 6184 / RFC 7741.
pub const VIDEO_CLOCK_RATE: u32 = 90_000;

const ANNEX_B_START: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Extract raw NAL unit slices (without 3- or 4-byte Annex-B start codes) from a byte buffer.
pub fn split_annex_b_nals(buf: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (start_code_pos, nal_data_pos)
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 3 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let data_start = starts[idx].1;
        let data_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            buf.len()
        };
        if data_start < data_end {
            nals.push(&buf[data_start..data_end]);
        }
    }
    nals
}

/// Returns `true` if an Annex-B frame contains an IDR keyframe slice (NAL type 5).
pub fn is_h264_keyframe(annex_b_frame: &[u8]) -> bool {
    split_annex_b_nals(annex_b_frame)
        .iter()
        .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5)
}

/// Incremental H.264 Annex-B stream splitter that emits complete Access Units (video frames).
///
/// Works with encoders that emit Access Unit Delimiters (NAL type 9, e.g. NVENC/x264 with `-aud 1`)
/// as well as encoders that omit AUDs (splitting on SPS/PPS/new VCL slice boundaries).
#[derive(Default)]
pub struct AnnexBFrameSplitter {
    buf: Vec<u8>,
    current_au: Vec<u8>,
    has_vcl_in_au: bool,
    last_sps: Option<Vec<u8>>,
    last_pps: Option<Vec<u8>>,
}

impl AnnexBFrameSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push raw bytes from the H.264 encoder stdout and return any completed Annex-B frames.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();

        // Find all start code positions in `self.buf`.
        let mut positions: Vec<(usize, usize)> = Vec::new();
        let mut i = 0;
        while i + 2 < self.buf.len() {
            if self.buf[i] == 0 && self.buf[i + 1] == 0 {
                if self.buf[i + 2] == 1 {
                    positions.push((i, i + 3));
                    i += 3;
                    continue;
                } else if i + 3 < self.buf.len() && self.buf[i + 2] == 0 && self.buf[i + 3] == 1 {
                    positions.push((i, i + 4));
                    i += 4;
                    continue;
                }
            }
            i += 1;
        }

        // We can only finalize NALs that have a following start code (so we know they are complete).
        if positions.len() < 2 {
            return frames;
        }

        for idx in 0..positions.len() - 1 {
            let nal_start = positions[idx].1;
            let nal_end = positions[idx + 1].0;
            if nal_start >= nal_end {
                continue;
            }
            let nal = self.buf[nal_start..nal_end].to_vec();
            self.ingest_nal(&nal, &mut frames);
        }

        // Keep the last incomplete NAL (starting at the last start code) in `self.buf`.
        let keep_from = positions.last().unwrap().0;
        self.buf.drain(..keep_from);
        frames
    }

    /// Flush any remaining buffered NAL/frame at EOF.
    #[allow(dead_code)]
    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        if !self.buf.is_empty() {
            let nals: Vec<Vec<u8>> = split_annex_b_nals(&self.buf)
                .into_iter()
                .map(|n| n.to_vec())
                .collect();
            self.buf.clear();
            for nal in nals {
                self.ingest_nal(&nal, &mut frames);
            }
        }
        if self.has_vcl_in_au && !self.current_au.is_empty() {
            frames.push(self.finalize_au());
        }
        frames
    }

    fn ingest_nal(&mut self, nal: &[u8], out: &mut Vec<Vec<u8>>) {
        if nal.is_empty() {
            return;
        }
        let nal_type = nal[0] & 0x1F;
        match nal_type {
            // Access Unit Delimiter (AUD): cleanly terminates previous frame if it had video data.
            9 => {
                if self.has_vcl_in_au {
                    out.push(self.finalize_au());
                }
                // Drop AUD itself from wire payload (not needed by RTP/WebRTC decoders).
            }
            // SPS / PPS / SEI: start of a new AU if we already saw VCL slices in the current AU.
            7 | 8 | 6 => {
                if self.has_vcl_in_au {
                    out.push(self.finalize_au());
                }
                if nal_type == 7 {
                    self.last_sps = Some(nal.to_vec());
                } else if nal_type == 8 {
                    self.last_pps = Some(nal.to_vec());
                }
                self.current_au.extend_from_slice(&ANNEX_B_START);
                self.current_au.extend_from_slice(nal);
            }
            // VCL slices (1 = non-IDR, 5 = IDR): if first_mb_in_slice == 0 (MSB of byte 1 is 1)
            // and we already have a VCL slice, start a new AU.
            1 | 5 => {
                let starts_new_pic = nal.len() > 1 && (nal[1] & 0x80) != 0;
                if self.has_vcl_in_au && starts_new_pic {
                    out.push(self.finalize_au());
                }
                // Guarantee SPS+PPS precede every IDR keyframe so mid-stream joiners decode instantly.
                if nal_type == 5 && !self.au_has_sps_pps() {
                    if let (Some(sps), Some(pps)) = (&self.last_sps, &self.last_pps) {
                        let mut prefix = Vec::with_capacity(sps.len() + pps.len() + 8);
                        prefix.extend_from_slice(&ANNEX_B_START);
                        prefix.extend_from_slice(sps);
                        prefix.extend_from_slice(&ANNEX_B_START);
                        prefix.extend_from_slice(pps);
                        prefix.extend_from_slice(&self.current_au);
                        self.current_au = prefix;
                    }
                }
                self.current_au.extend_from_slice(&ANNEX_B_START);
                self.current_au.extend_from_slice(nal);
                self.has_vcl_in_au = true;
            }
            _ => {
                self.current_au.extend_from_slice(&ANNEX_B_START);
                self.current_au.extend_from_slice(nal);
            }
        }
    }

    fn au_has_sps_pps(&self) -> bool {
        let mut has_sps = false;
        let mut has_pps = false;
        for nal in split_annex_b_nals(&self.current_au) {
            if !nal.is_empty() {
                match nal[0] & 0x1F {
                    7 => has_sps = true,
                    8 => has_pps = true,
                    _ => {}
                }
            }
        }
        has_sps && has_pps
    }

    fn finalize_au(&mut self) -> Vec<u8> {
        self.has_vcl_in_au = false;
        std::mem::take(&mut self.current_au)
    }
}

/// Packetize an Annex-B H.264 frame (plaintext or DAVE-encrypted) into RFC 6184 RTP payloads.
///
/// Returns `(payload_bytes, marker_bit)` pairs where `marker_bit` is `true` only on the final packet.
pub fn packetize_h264_frame(
    annex_b_frame: &[u8],
    max_payload: usize,
) -> Vec<(Vec<u8>, bool)> {
    let max_payload = max_payload.max(64);
    let nals: Vec<&[u8]> = split_annex_b_nals(annex_b_frame)
        .into_iter()
        .filter(|n| !n.is_empty() && (n[0] & 0x1F) != 9)
        .collect();

    let mut packets: Vec<(Vec<u8>, bool)> = Vec::new();
    for nal in nals {
        if nal.len() <= max_payload {
            // RFC 6184 §5.6: Single NAL Unit Packet
            packets.push((nal.to_vec(), false));
        } else {
            // RFC 6184 §5.8: FU-A Fragmentation Unit (type 28)
            let nal_header = nal[0];
            let fu_indicator = (nal_header & 0xE0) | 28;
            let nal_type = nal_header & 0x1F;
            let body = &nal[1..];
            let chunk_size = max_payload - 2;
            let total_chunks = body.len().div_ceil(chunk_size);
            for (idx, chunk) in body.chunks(chunk_size).enumerate() {
                let start_bit = if idx == 0 { 0x80 } else { 0x00 };
                let end_bit = if idx + 1 == total_chunks { 0x40 } else { 0x00 };
                let fu_header = start_bit | end_bit | nal_type;
                let mut pkt = Vec::with_capacity(2 + chunk.len());
                pkt.push(fu_indicator);
                pkt.push(fu_header);
                pkt.extend_from_slice(chunk);
                packets.push((pkt, false));
            }
        }
    }

    if let Some(last) = packets.last_mut() {
        last.1 = true;
    }
    packets
}

/// Reassembles incoming RFC 6184 H.264 RTP packets into Annex-B Access Units.
#[derive(Default)]
pub struct H264Depacketizer {
    current_ts: Option<u32>,
    frame_buf: Vec<u8>,
    fua_buf: Vec<u8>,
    in_fua: bool,
}

impl H264Depacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push one decrypted RTP payload. Returns `Some(annex_b_frame)` when a frame completes.
    pub fn push(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        let mut completed: Option<Vec<u8>> = None;
        if let Some(prev_ts) = self.current_ts {
            if prev_ts != timestamp {
                if !self.frame_buf.is_empty() {
                    completed = Some(std::mem::take(&mut self.frame_buf));
                }
                self.fua_buf.clear();
                self.in_fua = false;
            }
        }
        self.current_ts = Some(timestamp);

        let nal_type = payload[0] & 0x1F;
        match nal_type {
            // Single NAL unit (1..=23)
            1..=23 => {
                self.in_fua = false;
                self.fua_buf.clear();
                self.frame_buf.extend_from_slice(&ANNEX_B_START);
                self.frame_buf.extend_from_slice(payload);
            }
            // STAP-A (24): [header (1B)] [len (2B BE) | nal]...
            24 => {
                self.in_fua = false;
                self.fua_buf.clear();
                let mut off = 1;
                while off + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[off], payload[off + 1]]) as usize;
                    off += 2;
                    if off + len > payload.len() {
                        break;
                    }
                    self.frame_buf.extend_from_slice(&ANNEX_B_START);
                    self.frame_buf.extend_from_slice(&payload[off..off + len]);
                    off += len;
                }
            }
            // FU-A (28): [fu_indicator (1B)] [fu_header (1B)] [fragment...]
            28 if payload.len() >= 2 => {
                let fu_indicator = payload[0];
                let fu_header = payload[1];
                let is_start = (fu_header & 0x80) != 0;
                let is_end = (fu_header & 0x40) != 0;
                let orig_header = (fu_indicator & 0xE0) | (fu_header & 0x1F);

                if is_start {
                    self.fua_buf.clear();
                    self.fua_buf.extend_from_slice(&ANNEX_B_START);
                    self.fua_buf.push(orig_header);
                    self.fua_buf.extend_from_slice(&payload[2..]);
                    self.in_fua = true;
                } else if self.in_fua {
                    self.fua_buf.extend_from_slice(&payload[2..]);
                }

                if is_end && self.in_fua {
                    self.frame_buf.extend_from_slice(&self.fua_buf);
                    self.fua_buf.clear();
                    self.in_fua = false;
                }
            }
            _ => {}
        }

        if marker && !self.frame_buf.is_empty() {
            let frame = std::mem::take(&mut self.frame_buf);
            self.current_ts = None;
            return Some(frame);
        }
        completed
    }
}

/// Ring buffer of recently sent video RTP payloads for RFC 4588 RTX retransmission on NACK.
pub struct RtxCache {
    slots: Vec<Option<CachedPacket>>,
}

struct CachedPacket {
    seq: u16,
    timestamp: u32,
    payload: Vec<u8>,
}

impl RtxCache {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(16).next_power_of_two();
        Self {
            slots: (0..cap).map(|_| None).collect(),
        }
    }

    pub fn store(&mut self, seq: u16, timestamp: u32, payload: Vec<u8>) {
        let idx = (seq as usize) & (self.slots.len() - 1);
        self.slots[idx] = Some(CachedPacket {
            seq,
            timestamp,
            payload,
        });
    }

    /// Build an RFC 4588 RTX payload (`[OSN_hi, OSN_lo, ...orig_payload]`) and return `(timestamp, rtx_payload)`.
    pub fn build_rtx_payload(&self, orig_seq: u16) -> Option<(u32, Vec<u8>)> {
        let idx = (orig_seq as usize) & (self.slots.len() - 1);
        let entry = self.slots[idx].as_ref()?;
        if entry.seq != orig_seq {
            return None;
        }
        let mut out = Vec::with_capacity(2 + entry.payload.len());
        out.extend_from_slice(&orig_seq.to_be_bytes());
        out.extend_from_slice(&entry.payload);
        Some((entry.timestamp, out))
    }
}

/// Parsed RTCP feedback events relevant to video streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpFeedback {
    /// Generic NACK (PT=205, FMT=1): list of lost RTP sequence numbers to retransmit via RTX.
    Nack(Vec<u16>),
    /// Picture Loss Indication / Full Intra Request (PT=206, FMT=1 or 4): viewer wants a keyframe.
    KeyframeRequest,
}

/// Parse one or more compound RTCP feedback packets (RFC 4585).
pub fn parse_rtcp_feedback(rtcp: &[u8]) -> Vec<RtcpFeedback> {
    let mut events = Vec::new();
    let mut offset = 0;
    while offset + 4 <= rtcp.len() {
        let b0 = rtcp[offset];
        if (b0 >> 6) != 2 {
            break;
        }
        let fmt = b0 & 0x1F;
        let pt = rtcp[offset + 1];
        let words = u16::from_be_bytes([rtcp[offset + 2], rtcp[offset + 3]]) as usize;
        let pkt_len = (words + 1) * 4;
        if offset + pkt_len > rtcp.len() {
            break;
        }
        let body = &rtcp[offset..offset + pkt_len];
        match (pt, fmt) {
            // RTPFB Generic NACK: 12-byte header + N * 4-byte FCI (PID: u16, BLP: u16)
            (205, 1) if body.len() >= 16 => {
                let mut seqs = Vec::new();
                let mut fci = 12;
                while fci + 4 <= body.len() {
                    let pid = u16::from_be_bytes([body[fci], body[fci + 1]]);
                    let blp = u16::from_be_bytes([body[fci + 2], body[fci + 3]]);
                    seqs.push(pid);
                    for bit in 0..16u16 {
                        if (blp & (1 << bit)) != 0 {
                            seqs.push(pid.wrapping_add(1 + bit));
                        }
                    }
                    fci += 4;
                }
                if !seqs.is_empty() {
                    events.push(RtcpFeedback::Nack(seqs));
                }
            }
            // PSFB PLI (1) or FIR (4)
            (206, 1) | (206, 4) => {
                events.push(RtcpFeedback::KeyframeRequest);
            }
            _ => {}
        }
        offset += pkt_len;
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packetize_and_depacketize_single_and_fua_round_trip() {
        let mut frame = Vec::new();
        // SPS (small, single NAL)
        frame.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1F, 0x96, 0x54]);
        // PPS (small, single NAL)
        frame.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80]);
        // Large IDR slice (3500 bytes -> 3 FU-A fragments at 1180 MTU)
        frame.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        for i in 0..3500usize {
            frame.push((i % 251) as u8);
        }

        let pkts = packetize_h264_frame(&frame, VIDEO_RTP_MAX_PAYLOAD);
        assert_eq!(pkts.len(), 5); // SPS + PPS + 3 FU-A
        for (idx, (payload, marker)) in pkts.iter().enumerate() {
            assert!(payload.len() <= VIDEO_RTP_MAX_PAYLOAD);
            assert_eq!(*marker, idx + 1 == pkts.len());
        }

        let mut depkt = H264Depacketizer::new();
        let mut reconstructed = None;
        for (payload, marker) in &pkts {
            reconstructed = depkt.push(90_000, *marker, payload);
        }
        assert_eq!(reconstructed.unwrap(), frame);
    }

    #[test]
    fn annex_b_splitter_handles_aud_and_prepends_sps_pps_to_idr() {
        let mut splitter = AnnexBFrameSplitter::new();
        let mut stream = Vec::new();
        // Frame 1: AUD + SPS + PPS + IDR
        stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0xAA, 0xBB]);
        // Frame 2: AUD + P-frame
        stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x11, 0x22]);
        // Frame 3: AUD + IDR without SPS/PPS -> splitter should auto-prepend cached SPS+PPS!
        stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0xCC, 0xDD]);

        // Feed in small fragmented chunks to simulate OS pipe reads.
        let mut out = Vec::new();
        for chunk in stream.chunks(7) {
            out.extend(splitter.push(chunk));
        }
        out.extend(splitter.flush());

        assert_eq!(out.len(), 3);
        assert!(is_h264_keyframe(&out[0]));
        assert!(!is_h264_keyframe(&out[1]));
        assert!(is_h264_keyframe(&out[2]));
        let nals_f3 = split_annex_b_nals(&out[2]);
        assert_eq!(nals_f3.len(), 3); // SPS, PPS, IDR
        assert_eq!(nals_f3[0][0] & 0x1F, 7);
        assert_eq!(nals_f3[1][0] & 0x1F, 8);
        assert_eq!(nals_f3[2][0] & 0x1F, 5);
    }

    #[test]
    fn rtx_cache_and_rtcp_nack_pli_parse() {
        let mut cache = RtxCache::new(64);
        cache.store(100, 180_000, vec![0xAA, 0xBB, 0xCC]);
        let (ts, rtx) = cache.build_rtx_payload(100).unwrap();
        assert_eq!(ts, 180_000);
        assert_eq!(rtx, vec![0x00, 0x64, 0xAA, 0xBB, 0xCC]);
        assert!(cache.build_rtx_payload(101).is_none());

        // Build compound RTCP: NACK(pid=100, blp=0b101 -> 100, 101, 103) + PLI
        let mut rtcp = Vec::new();
        // NACK: V=2, FMT=1, PT=205, len=3 (16 bytes)
        rtcp.extend_from_slice(&[0x81, 205, 0x00, 0x03]);
        rtcp.extend_from_slice(&[0; 8]); // sender SSRC + media SSRC
        rtcp.extend_from_slice(&100u16.to_be_bytes());
        rtcp.extend_from_slice(&0b0000_0000_0000_0101u16.to_be_bytes());
        // PLI: V=2, FMT=1, PT=206, len=2 (12 bytes)
        rtcp.extend_from_slice(&[0x81, 206, 0x00, 0x02]);
        rtcp.extend_from_slice(&[0; 8]);

        let events = parse_rtcp_feedback(&rtcp);
        assert_eq!(
            events,
            vec![
                RtcpFeedback::Nack(vec![100, 101, 103]),
                RtcpFeedback::KeyframeRequest,
            ]
        );
    }
}
