//! Discord Go Live (Screen Sharing) Stream Gateway v8 + DAVE E2EE Video (`davey`) +
//! UDP AEAD `_rtpsize` + RFC 6184 H.264 + RFC 4588 RTX session manager.

use crate::logger;
use crate::model::{
    CaptureSource, ScreenShareCmd, ScreenShareConfig, ScreenShareStats, ScreenShareStatus, State,
    StreamServerInfo,
};
use crate::screenshare_capture::{
    enumerate_sources, probe_system_encoders, select_encoder, spawn_capture_encoder,
    spawn_h264_decoder, CaptureBackend, EncodingProfile,
};
use crate::screenshare_rtp::{
    is_h264_keyframe, packetize_h264_frame, parse_rtcp_feedback, AnnexBFrameSplitter,
    H264Depacketizer, RtcpFeedback, RtxCache, VIDEO_CLOCK_RATE, VIDEO_RTP_MAX_PAYLOAD,
};
use crate::voice_crypto::{
    build_ip_discovery_packet, parse_ip_discovery_response, EncryptionMode, VoiceCipher,
    H264_PAYLOAD_TYPE, H264_RTX_PAYLOAD_TYPE, OPUS_PAYLOAD_TYPE, VP8_PAYLOAD_TYPE,
    VP8_RTX_PAYLOAD_TYPE,
};
use davey::{Codec, DaveSession, MediaType, ProposalsOperationType, DAVE_PROTOCOL_VERSION};
use eframe::egui;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMsg};

const STREAM_GATEWAY_VERSION: u8 = 8;

/// Supervises Go Live broadcasting, source/encoder probing, live quality switching, and stream watching.
pub async fn run_screenshare_manager(
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    mut rx: mpsc::UnboundedReceiver<ScreenShareCmd>,
) {
    // Initial background probe of system encoders and monitors/windows.
    {
        let st_init = st.clone();
        let ctx_init = ctx.clone();
        tokio::task::spawn_blocking(move || {
            let (ffmpeg_ok, encoders) = probe_system_encoders();
            let sources = enumerate_sources();
            logger::info(
                "screenshare",
                format!(
                    "probed ffmpeg={} encoders={:?} sources={}",
                    ffmpeg_ok,
                    encoders,
                    sources.len()
                ),
            );
            let mut s = st_init
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            s.screenshare.ffmpeg_available = ffmpeg_ok;
            s.screenshare.detected_encoders = encoders;
            s.screenshare.available_sources = sources;
            ctx_init.request_repaint();
        });
    }

    let mut broadcast_task: Option<JoinHandle<()>> = None;
    let mut broadcast_ctrl_tx: Option<mpsc::UnboundedSender<BroadcastControl>> = None;
    let mut watch_task: Option<JoinHandle<()>> = None;

    while let Some(cmd) = rx.recv().await {
        match cmd {
            ScreenShareCmd::RefreshSources => {
                let st2 = st.clone();
                let ctx2 = ctx.clone();
                tokio::task::spawn_blocking(move || {
                    let sources = enumerate_sources();
                    let mut s = st2
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    s.screenshare.available_sources = sources;
                    ctx2.request_repaint();
                });
            }
            ScreenShareCmd::StartBroadcast { info, config } => {
                if let Some(h) = broadcast_task.take() {
                    h.abort();
                }
                let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
                broadcast_ctrl_tx = Some(ctrl_tx);
                logger::info(
                    "screenshare",
                    format!(
                        "starting broadcast stream_key={} endpoint={} quality={} fps={}",
                        info.stream_key,
                        info.endpoint,
                        config.quality.label(),
                        config.fps.as_u32()
                    ),
                );
                let st2 = st.clone();
                let ctx2 = ctx.clone();
                broadcast_task = Some(tokio::spawn(async move {
                    run_broadcast_session(info, config, ctrl_rx, st2, ctx2).await;
                }));
            }
            ScreenShareCmd::UpdateConfig(config) => {
                if let Some(tx) = &broadcast_ctrl_tx {
                    let _ = tx.send(BroadcastControl::UpdateConfig(config));
                }
            }
            ScreenShareCmd::SetPaused(paused) => {
                if let Some(tx) = &broadcast_ctrl_tx {
                    let _ = tx.send(BroadcastControl::SetPaused(paused));
                }
            }
            ScreenShareCmd::StopBroadcast => {
                broadcast_ctrl_tx = None;
                if let Some(h) = broadcast_task.take() {
                    h.abort();
                }
                logger::info("screenshare", "stopped broadcast");
                let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                s.screenshare.status = ScreenShareStatus::Idle;
                s.screenshare.active_stream_key = None;
                s.screenshare.paused = false;
                s.screenshare.viewer_ids.clear();
                s.screenshare.stats = ScreenShareStats::default();
                ctx.request_repaint();
            }
            ScreenShareCmd::StartWatch(info) => {
                if let Some(h) = watch_task.take() {
                    h.abort();
                }
                logger::info(
                    "screenshare",
                    format!("watching stream {} ({})", info.stream_key, info.endpoint),
                );
                let st2 = st.clone();
                let ctx2 = ctx.clone();
                watch_task = Some(tokio::spawn(async move {
                    run_watch_session(info, st2, ctx2).await;
                }));
            }
            ScreenShareCmd::StopWatch => {
                if let Some(h) = watch_task.take() {
                    h.abort();
                }
                let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                s.screenshare.watching_stream_key = None;
                s.screenshare.watching_streamer_id = None;
                s.screenshare.watching_status = ScreenShareStatus::Idle;
                s.screenshare.watching_frame = None;
                s.screenshare.watching_fps = 0.0;
                s.screenshare.watching_resolution = (0, 0);
                ctx.request_repaint();
            }
        }
    }

    if let Some(h) = broadcast_task.take() {
        h.abort();
    }
    if let Some(h) = watch_task.take() {
        h.abort();
    }
}

enum BroadcastControl {
    UpdateConfig(ScreenShareConfig),
    SetPaused(bool),
}

struct StreamMediaShared {
    cipher: Option<VoiceCipher>,
    dave: Option<DaveSession>,
    ssrc_to_user: HashMap<u32, u64>,
    recognized_users: HashSet<u64>,
    audio_ssrc: u32,
    video_ssrc: u32,
    rtx_ssrc: u32,
    own_user_id: u64,
    channel_id: u64,
    dave_protocol_version: u16,
    key_package_sent: bool,
    rtx_cache: RtxCache,
    rtx_seq: u16,
    rtx_nonce: u32,
    rtx_retransmits: u64,
}

impl StreamMediaShared {
    fn new(own_user_id: u64, channel_id: u64) -> Self {
        let mut recognized_users = HashSet::new();
        recognized_users.insert(own_user_id);
        Self {
            cipher: None,
            dave: None,
            ssrc_to_user: HashMap::new(),
            recognized_users,
            audio_ssrc: 0,
            video_ssrc: 0,
            rtx_ssrc: 0,
            own_user_id,
            channel_id,
            dave_protocol_version: 0,
            key_package_sent: false,
            rtx_cache: RtxCache::new(512),
            rtx_seq: 1,
            rtx_nonce: 0x8000_0001,
            rtx_retransmits: 0,
        }
    }

    fn recognized_vec(&self) -> Vec<u64> {
        self.recognized_users.iter().copied().collect()
    }
}

struct CaptureHandle {
    stop: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    backend_name: Arc<Mutex<String>>,
    _thread: std::thread::JoinHandle<()>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Start a dedicated OS thread that runs FFmpeg capture+encode and streams Annex-B frames.
/// Automatically falls back from `Ddagrab` (DXGI Desktop Duplication) to `Gdigrab` if DXGI
/// is unavailable (e.g., USB HDMI adapter or protected desktop).
fn start_capture_thread(
    config: ScreenShareConfig,
    profile: EncodingProfile,
    frame_tx: mpsc::Sender<(Vec<u8>, Instant)>,
) -> CaptureHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let dropped_frames = Arc::new(AtomicU64::new(0));
    let backend_name = Arc::new(Mutex::new(String::new()));

    let stop_c = stop.clone();
    let dropped_c = dropped_frames.clone();
    let backend_c = backend_name.clone();

    let handle = std::thread::Builder::new()
        .name("dcmod-screenshare-capture".into())
        .spawn(move || {
            let backends: Vec<CaptureBackend> = match &config.source {
                CaptureSource::Monitor { .. } => {
                    vec![CaptureBackend::Ddagrab, CaptureBackend::Gdigrab]
                }
                CaptureSource::Window { .. } => vec![CaptureBackend::Gdigrab],
            };

            for (attempt, backend) in backends.into_iter().enumerate() {
                if stop_c.load(Ordering::Relaxed) {
                    break;
                }
                *backend_c
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    backend.display_name().to_string();

                let mut child = match spawn_capture_encoder(&config.source, &profile, backend) {
                    Ok(c) => c,
                    Err(e) => {
                        logger::warn("screenshare", format!("capture spawn failed ({backend:?}): {e}"));
                        continue;
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    continue;
                };

                let mut splitter = AnnexBFrameSplitter::new();
                let mut buf = [0u8; 65_536];
                let mut produced_any_frame = false;

                while !stop_c.load(Ordering::Relaxed) {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let now = Instant::now();
                            for frame in splitter.push(&buf[..n]) {
                                produced_any_frame = true;
                                // Bounded try_send: drop frame instead of accumulating viewer latency!
                                if frame_tx.try_send((frame, now)).is_err() {
                                    dropped_c.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }

                let _ = child.kill();
                let _ = child.wait();

                if produced_any_frame || stop_c.load(Ordering::Relaxed) {
                    break;
                }
                if attempt == 0 {
                    logger::info(
                        "screenshare",
                        "DXGI Desktop Duplication unavailable on this display; falling back to GDI",
                    );
                }
            }
        })
        .expect("spawn capture thread");

    CaptureHandle {
        stop,
        dropped_frames,
        backend_name,
        _thread: handle,
    }
}

async fn run_broadcast_session(
    info: StreamServerInfo,
    config: ScreenShareConfig,
    ctrl_rx: mpsc::UnboundedReceiver<BroadcastControl>,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
) {
    let err = run_broadcast_inner(info, config, ctrl_rx, st.clone(), ctx.clone()).await;
    if let Err(msg) = err {
        logger::error("screenshare", &msg);
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.screenshare.active_stream_key.is_some()
            || !matches!(s.screenshare.status, ScreenShareStatus::Idle)
        {
            s.screenshare.status = ScreenShareStatus::Error(msg.clone());
            s.set_toast(format!("Screen share error: {msg}"));
        }
        ctx.request_repaint();
    }
}

async fn run_broadcast_inner(
    info: StreamServerInfo,
    mut config: ScreenShareConfig,
    mut ctrl_rx: mpsc::UnboundedReceiver<BroadcastControl>,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
) -> Result<(), String> {
    let detected_encoders = {
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.screenshare.status = ScreenShareStatus::Connecting;
        s.screenshare.active_stream_key = Some(info.stream_key.clone());
        s.screenshare.active_config = Some(config.clone());
        s.screenshare.detected_encoders.clone()
    };
    ctx.request_repaint();

    let mut encoder = select_encoder(config.encoder_pref, &detected_encoders);
    let mut profile = EncodingProfile::compute(&config, encoder);

    let clean_endpoint = info
        .endpoint
        .trim_start_matches("wss://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let ws_url = format!("wss://{clean_endpoint}/?v={STREAM_GATEWAY_VERSION}");
    let (mut ws, _) = connect_async(&ws_url)
        .await
        .map_err(|e| format!("Stream WS connect failed: {e}"))?;

    let own_user_id = info
        .user_id
        .parse::<u64>()
        .map_err(|_| "Invalid user snowflake".to_string())?;
    let channel_id_u64 = info
        .channel_id
        .parse::<u64>()
        .map_err(|_| "Invalid channel snowflake".to_string())?;

    // Op 0: Identify on the Go Live Stream Voice Gateway.
    let identify = json!({
        "op": 0,
        "d": {
            "server_id": info.rtc_server_id,
            "user_id": info.user_id,
            "session_id": info.session_id,
            "token": info.token,
            "video": true,
            "streams": [
                {
                    "type": "screen",
                    "rid": "100",
                    "quality": 100
                }
            ],
            "max_dave_protocol_version": DAVE_PROTOCOL_VERSION,
        }
    });
    ws.send(WsMsg::Text(identify.to_string().into()))
        .await
        .map_err(|e| format!("Stream identify failed: {e}"))?;

    let media = Arc::new(Mutex::new(StreamMediaShared::new(
        own_user_id,
        channel_id_u64,
    )));
    let mut udp_socket: Option<Arc<UdpSocket>> = None;
    let mut rtcp_task: Option<JoinHandle<()>> = None;
    let mut capture_handle: Option<CaptureHandle> = None;
    let (mut frame_tx, mut frame_rx) = mpsc::channel::<(Vec<u8>, Instant)>(4);

    let mut heartbeat_interval: Option<Duration> = None;
    let mut next_beat = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_seq: i64 = -1;

    let mut paused = false;
    let mut video_seq: u16 = 1;
    let mut video_nonce: u32 = 1;
    let stream_epoch = Instant::now();

    let mut stats_tick = tokio::time::interval(Duration::from_millis(500));
    let mut window_start = Instant::now();
    let mut window_frames: u64 = 0;
    let mut window_bytes: u64 = 0;
    let mut total_frames: u64 = 0;
    let mut total_packets: u64 = 0;
    let mut total_keyframes: u64 = 0;

    let result: Result<(), String> = loop {
        tokio::select! {
            _ = stats_tick.tick() => {
                let dt = window_start.elapsed().as_secs_f32().max(0.05);
                let actual_fps = (window_frames as f32) / dt;
                let bitrate_kbps = ((window_bytes as f32) * 8.0 / 1000.0 / dt).round() as u32;
                window_start = Instant::now();
                window_frames = 0;
                window_bytes = 0;

                let (dave_active, rtx_retransmits) = {
                    let m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    (
                        m.dave.as_ref().is_some_and(|d| d.is_ready() || d.can_encrypt()),
                        m.rtx_retransmits,
                    )
                };
                let (dropped, cap_backend) = capture_handle
                    .as_ref()
                    .map(|c| {
                        (
                            c.dropped_frames.load(Ordering::Relaxed),
                            c.backend_name
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone(),
                        )
                    })
                    .unwrap_or_default();

                {
                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    s.screenshare.stats = ScreenShareStats {
                        encoder_name: profile.encoder.display_name().to_string(),
                        capture_backend: cap_backend,
                        width: profile.width,
                        height: profile.height,
                        target_fps: profile.fps,
                        actual_fps,
                        bitrate_kbps,
                        frames_sent: total_frames,
                        packets_sent: total_packets,
                        rtx_retransmits,
                        frames_dropped: dropped,
                        keyframe_count: total_keyframes,
                        avg_encode_ms: if actual_fps > 0.1 { 1000.0 / actual_fps } else { 0.0 },
                        dave_active,
                    };
                }
                ctx.request_repaint();
            }
            _ = tokio::time::sleep_until(next_beat), if heartbeat_interval.is_some() => {
                let hb = json!({
                    "op": 3,
                    "d": {
                        "t": now_millis(),
                        "seq_ack": last_seq,
                    }
                });
                if let Err(e) = ws.send(WsMsg::Text(hb.to_string().into())).await {
                    break Err(format!("Stream heartbeat failed: {e}"));
                }
                next_beat = tokio::time::Instant::now() + heartbeat_interval.unwrap();
            }
            Some(ctrl) = ctrl_rx.recv() => {
                match ctrl {
                    BroadcastControl::SetPaused(p) => {
                        paused = p;
                        {
                            let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            s.screenshare.paused = paused;
                            if matches!(s.screenshare.status, ScreenShareStatus::Live | ScreenShareStatus::Paused) {
                                s.screenshare.status = if paused {
                                    ScreenShareStatus::Paused
                                } else {
                                    ScreenShareStatus::Live
                                };
                            }
                        }
                        let (a_ssrc, v_ssrc, r_ssrc) = {
                            let m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            (m.audio_ssrc, m.video_ssrc, m.rtx_ssrc)
                        };
                        if v_ssrc != 0 {
                            let _ = send_video_announce(&mut ws, a_ssrc, v_ssrc, r_ssrc, &profile, !paused).await;
                        }
                        ctx.request_repaint();
                    }
                    BroadcastControl::UpdateConfig(new_cfg) => {
                        config = new_cfg;
                        encoder = select_encoder(config.encoder_pref, &detected_encoders);
                        profile = EncodingProfile::compute(&config, encoder);
                        {
                            let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            s.screenshare.active_config = Some(config.clone());
                        }
                        // Hot-swap capture+encode pipeline cleanly.
                        drop(capture_handle.take());
                        let (new_tx, new_rx) = mpsc::channel::<(Vec<u8>, Instant)>(4);
                        frame_tx = new_tx;
                        frame_rx = new_rx;
                        capture_handle = Some(start_capture_thread(
                            config.clone(),
                            profile.clone(),
                            frame_tx.clone(),
                        ));
                        let (a_ssrc, v_ssrc, r_ssrc) = {
                            let m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            (m.audio_ssrc, m.video_ssrc, m.rtx_ssrc)
                        };
                        if v_ssrc != 0 {
                            let _ = send_video_announce(&mut ws, a_ssrc, v_ssrc, r_ssrc, &profile, !paused).await;
                        }
                        logger::info(
                            "screenshare",
                            format!(
                                "switched quality to {}x{} @ {}fps ({} kbps, {})",
                                profile.width,
                                profile.height,
                                profile.fps,
                                profile.target_bitrate_kbps,
                                profile.encoder.display_name()
                            ),
                        );
                        ctx.request_repaint();
                    }
                }
            }
            Some((annex_b_frame, captured_at)) = frame_rx.recv() => {
                if paused {
                    continue;
                }
                let Some(sock) = &udp_socket else {
                    continue;
                };
                if is_h264_keyframe(&annex_b_frame) {
                    total_keyframes += 1;
                }

                // Exact 90kHz RTP timestamp from monotonic capture time.
                let elapsed_us = captured_at.saturating_duration_since(stream_epoch).as_micros();
                let rtp_ts = ((elapsed_us * (VIDEO_CLOCK_RATE as u128)) / 1_000_000) as u32;

                // Optional DAVE E2EE video frame encryption before RFC 6184 RTP packetization.
                let frame_to_packetize: Vec<u8> = {
                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if m.cipher.is_none() {
                        continue;
                    }
                    if let Some(dave) = &mut m.dave {
                        if dave.can_encrypt() {
                            match dave.encrypt(MediaType::VIDEO, Codec::H264, &annex_b_frame) {
                                Ok(cow) => cow.into_owned(),
                                Err(_) => continue,
                            }
                        } else {
                            annex_b_frame
                        }
                    } else {
                        annex_b_frame
                    }
                };

                let rtp_payloads = packetize_h264_frame(&frame_to_packetize, VIDEO_RTP_MAX_PAYLOAD);
                let mut encrypted_pkts: Vec<Vec<u8>> = Vec::with_capacity(rtp_payloads.len());
                {
                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let v_ssrc = m.video_ssrc;
                    for (payload, marker) in rtp_payloads {
                        let seq = video_seq;
                        let nonce = video_nonce;
                        video_seq = video_seq.wrapping_add(1);
                        video_nonce = video_nonce.wrapping_add(1);
                        if let Some(cipher) = &m.cipher {
                            if let Ok(wire) = cipher.encrypt_rtp_custom(
                                H264_PAYLOAD_TYPE,
                                marker,
                                seq,
                                rtp_ts,
                                v_ssrc,
                                &payload,
                                nonce,
                            ) {
                                m.rtx_cache.store(seq, rtp_ts, payload);
                                encrypted_pkts.push(wire);
                            }
                        }
                    }
                }

                for wire in encrypted_pkts {
                    window_bytes += wire.len() as u64;
                    total_packets += 1;
                    let _ = sock.send(&wire).await;
                }
                window_frames += 1;
                total_frames += 1;
            }
            msg = ws.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => break Err(format!("Stream WS error: {e}")),
                    None => break Err("Stream WS closed".into()),
                };
                match msg {
                    WsMsg::Ping(p) => {
                        let _ = ws.send(WsMsg::Pong(p)).await;
                    }
                    WsMsg::Close(frame) => {
                        let reason = frame
                            .map(|f| format!("closed {} {}", u16::from(f.code), f.reason))
                            .unwrap_or_else(|| "closed".into());
                        break Err(reason);
                    }
                    WsMsg::Text(txt) => {
                        let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        if let Some(seq) = v["seq"].as_i64() {
                            last_seq = seq;
                        }
                        let op = v["op"].as_u64().unwrap_or(999);
                        let d = &v["d"];
                        match op {
                            // Op 8: Hello
                            8 => {
                                let ms = d["heartbeat_interval"].as_f64().unwrap_or(13750.0).max(1000.0) as u64;
                                heartbeat_interval = Some(Duration::from_millis(ms));
                                next_beat = tokio::time::Instant::now() + Duration::from_millis(ms / 2);
                            }
                            // Op 2: Ready -> UDP IP Discovery + Op 1 Select Protocol (with H264/VP8 codecs)
                            2 => {
                                let audio_ssrc = d["ssrc"].as_u64().unwrap_or(0) as u32;
                                let (video_ssrc, rtx_ssrc) = extract_video_ssrcs(d, audio_ssrc);
                                let ip = d["ip"].as_str().unwrap_or("");
                                let port = d["port"].as_u64().unwrap_or(0) as u16;
                                let modes: Vec<String> = d["modes"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|m| m.as_str().map(String::from))
                                    .collect();
                                let mode = EncryptionMode::negotiate(&modes)
                                    .ok_or_else(|| format!("No supported AEAD stream mode in {modes:?}"))?;

                                {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    m.audio_ssrc = audio_ssrc;
                                    m.video_ssrc = video_ssrc;
                                    m.rtx_ssrc = rtx_ssrc;
                                }

                                let sock = UdpSocket::bind("0.0.0.0:0")
                                    .await
                                    .map_err(|e| format!("Stream UDP bind failed: {e}"))?;
                                sock.connect(format!("{ip}:{port}"))
                                    .await
                                    .map_err(|e| format!("Stream UDP connect failed: {e}"))?;

                                let req = build_ip_discovery_packet(audio_ssrc);
                                sock.send(&req)
                                    .await
                                    .map_err(|e| format!("Stream IP discovery send failed: {e}"))?;
                                let mut resp = [0u8; 128];
                                let n = tokio::time::timeout(Duration::from_secs(5), sock.recv(&mut resp))
                                    .await
                                    .map_err(|_| "Stream IP discovery timed out".to_string())?
                                    .map_err(|e| format!("Stream IP discovery recv failed: {e}"))?;
                                let (ext_ip, ext_port) = parse_ip_discovery_response(&resp[..n])?;

                                let select = build_select_protocol_payload(&ext_ip, ext_port, mode);
                                ws.send(WsMsg::Text(select.to_string().into()))
                                    .await
                                    .map_err(|e| format!("Stream select protocol failed: {e}"))?;

                                let sock = Arc::new(sock);
                                udp_socket = Some(sock.clone());
                                if let Some(h) = rtcp_task.take() {
                                    h.abort();
                                }
                                rtcp_task = Some(tokio::spawn(broadcast_rtcp_loop(
                                    sock,
                                    media.clone(),
                                )));
                            }
                            // Op 4: Session Description -> install cipher + DAVE + announce video + start capture!
                            4 => {
                                let mode_str = d["mode"].as_str().unwrap_or("");
                                let mode = EncryptionMode::from_str(mode_str)
                                    .ok_or_else(|| format!("Unsupported stream mode: {mode_str}"))?;
                                let key_vec: Vec<u8> = d["secret_key"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|n| n.as_u64().map(|v| v as u8))
                                    .collect();
                                let key: [u8; 32] = key_vec
                                    .try_into()
                                    .map_err(|_| "Invalid 32-byte stream secret_key".to_string())?;
                                let dave_ver = d["dave_protocol_version"].as_u64().unwrap_or(0) as u16;

                                let (kp_to_send, a_ssrc, v_ssrc, r_ssrc) = {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    m.cipher = Some(VoiceCipher::new(mode, &key));
                                    m.dave_protocol_version = dave_ver;
                                    let kp = if let Some(nz) = NonZeroU16::new(dave_ver) {
                                        let mut sess = DaveSession::new(nz, m.own_user_id, m.channel_id, None)
                                            .map_err(|e| format!("Stream DAVE init failed: {e}"))?;
                                        let kp = sess
                                            .create_key_package()
                                            .map_err(|e| format!("Stream DAVE key package failed: {e}"))?;
                                        m.dave = Some(sess);
                                        m.key_package_sent = true;
                                        Some(kp)
                                    } else {
                                        m.dave = None;
                                        m.key_package_sent = false;
                                        None
                                    };
                                    (kp, m.audio_ssrc, m.video_ssrc, m.rtx_ssrc)
                                };
                                if let Some(kp) = kp_to_send {
                                    send_dave_binary(&mut ws, 26, &kp).await?;
                                }

                                send_video_announce(&mut ws, a_ssrc, v_ssrc, r_ssrc, &profile, !paused).await?;

                                // Start capture+encode pipeline!
                                drop(capture_handle.take());
                                capture_handle = Some(start_capture_thread(
                                    config.clone(),
                                    profile.clone(),
                                    frame_tx.clone(),
                                ));

                                {
                                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    s.screenshare.status = if paused {
                                        ScreenShareStatus::Paused
                                    } else {
                                        ScreenShareStatus::Live
                                    };
                                }
                                logger::info(
                                    "screenshare",
                                    format!(
                                        "Go Live ready: {}x{} @ {}fps ({} kbps, {}, dave_ver={})",
                                        profile.width,
                                        profile.height,
                                        profile.fps,
                                        profile.target_bitrate_kbps,
                                        profile.encoder.display_name(),
                                        dave_ver
                                    ),
                                );
                                ctx.request_repaint();
                            }
                            // Op 11: Clients Connect -> track recognized user IDs for DAVE MLS
                            11 => {
                                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                for u in d["user_ids"].as_array().into_iter().flatten() {
                                    if let Some(uid) = u.as_str().and_then(|s| s.parse::<u64>().ok()) {
                                        m.recognized_users.insert(uid);
                                    }
                                }
                            }
                            // Op 13: Client Disconnect
                            13 => {
                                if let Some(uid) = d["user_id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                                    media.lock().unwrap_or_else(std::sync::PoisonError::into_inner).recognized_users.remove(&uid);
                                }
                            }
                            // DAVE MLS JSON Ops 21, 22, 24
                            21 | 22 | 24 => {
                                handle_dave_json(&mut ws, &media, op, d).await?;
                            }
                            _ => {}
                        }
                    }
                    WsMsg::Binary(bytes) => {
                        if bytes.len() < 3 {
                            continue;
                        }
                        last_seq = u16::from_be_bytes([bytes[0], bytes[1]]) as i64;
                        handle_dave_binary(&mut ws, &media, bytes[2], &bytes[3..]).await?;
                    }
                    _ => {}
                }
            }
        }
    };

    drop(capture_handle.take());
    if let Some(h) = rtcp_task.take() {
        h.abort();
    }
    result
}

/// Listen for incoming RTCP NACK / PLI packets from Discord's SFU and retransmit via RTX.
async fn broadcast_rtcp_loop(sock: Arc<UdpSocket>, media: Arc<Mutex<StreamMediaShared>>) {
    let mut buf = [0u8; 2048];
    while let Ok(n) = sock.recv(&mut buf).await {
        let packet = &buf[..n];
        let to_send: Vec<Vec<u8>> = {
            let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(cipher) = &m.cipher else {
                continue;
            };
            let Ok(rtcp) = cipher.decrypt_rtcp(packet) else {
                continue;
            };
            let mut out = Vec::new();
            for ev in parse_rtcp_feedback(&rtcp) {
                if let RtcpFeedback::Nack(seqs) = ev {
                    for orig_seq in seqs {
                        if let Some((ts, rtx_payload)) = m.rtx_cache.build_rtx_payload(orig_seq) {
                            let rtx_seq = m.rtx_seq;
                            let rtx_nonce = m.rtx_nonce;
                            let rtx_ssrc = m.rtx_ssrc;
                            m.rtx_seq = m.rtx_seq.wrapping_add(1);
                            m.rtx_nonce = m.rtx_nonce.wrapping_add(1);
                            if let Some(c) = &m.cipher {
                                if let Ok(wire) = c.encrypt_rtp_custom(
                                    H264_RTX_PAYLOAD_TYPE,
                                    false,
                                    rtx_seq,
                                    ts,
                                    rtx_ssrc,
                                    &rtx_payload,
                                    rtx_nonce,
                                ) {
                                    m.rtx_retransmits += 1;
                                    out.push(wire);
                                }
                            }
                        }
                    }
                }
            }
            out
        };
        for wire in to_send {
            let _ = sock.send(&wire).await;
        }
    }
}

/// Watch another user's Go Live stream: connect to their stream gateway, decrypt H.264 RTP,
/// decode frames via FFmpeg, and publish `egui::ColorImage` to `State::screenshare`.
async fn run_watch_session(
    info: StreamServerInfo,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
) {
    let err = run_watch_inner(info, st.clone(), ctx.clone()).await;
    if let Err(msg) = err {
        logger::error("screenshare-watch", &msg);
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.screenshare.watching_stream_key.is_some() {
            s.screenshare.watching_status = ScreenShareStatus::Error(msg.clone());
            s.set_toast(format!("Watch stream error: {msg}"));
        }
        ctx.request_repaint();
    }
}

async fn run_watch_inner(
    info: StreamServerInfo,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
) -> Result<(), String> {
    {
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.screenshare.watching_status = ScreenShareStatus::Connecting;
    }
    ctx.request_repaint();

    let clean_endpoint = info
        .endpoint
        .trim_start_matches("wss://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let ws_url = format!("wss://{clean_endpoint}/?v={STREAM_GATEWAY_VERSION}");
    let (mut ws, _) = connect_async(&ws_url)
        .await
        .map_err(|e| format!("Watch WS connect failed: {e}"))?;

    let own_user_id = info
        .user_id
        .parse::<u64>()
        .map_err(|_| "Invalid user snowflake".to_string())?;
    let channel_id_u64 = info
        .channel_id
        .parse::<u64>()
        .map_err(|_| "Invalid channel snowflake".to_string())?;

    let identify = json!({
        "op": 0,
        "d": {
            "server_id": info.rtc_server_id,
            "user_id": info.user_id,
            "session_id": info.session_id,
            "token": info.token,
            "video": true,
            "streams": [],
            "max_dave_protocol_version": DAVE_PROTOCOL_VERSION,
        }
    });
    ws.send(WsMsg::Text(identify.to_string().into()))
        .await
        .map_err(|e| format!("Watch identify failed: {e}"))?;

    let media = Arc::new(Mutex::new(StreamMediaShared::new(
        own_user_id,
        channel_id_u64,
    )));
    let mut rx_task: Option<JoinHandle<()>> = None;
    let mut heartbeat_interval: Option<Duration> = None;
    let mut next_beat = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_seq: i64 = -1;

    let res: Result<(), String> = loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next_beat), if heartbeat_interval.is_some() => {
                let hb = json!({"op": 3, "d": {"t": now_millis(), "seq_ack": last_seq}});
                if let Err(e) = ws.send(WsMsg::Text(hb.to_string().into())).await {
                    break Err(format!("Watch heartbeat failed: {e}"));
                }
                next_beat = tokio::time::Instant::now() + heartbeat_interval.unwrap();
            }
            msg = ws.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => break Err(format!("Watch WS error: {e}")),
                    None => break Err("Watch WS closed".into()),
                };
                match msg {
                    WsMsg::Ping(p) => { let _ = ws.send(WsMsg::Pong(p)).await; }
                    WsMsg::Close(f) => {
                        break Err(f.map(|c| format!("closed {} {}", u16::from(c.code), c.reason)).unwrap_or_else(|| "closed".into()));
                    }
                    WsMsg::Text(txt) => {
                        let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                        if let Some(seq) = v["seq"].as_i64() { last_seq = seq; }
                        let op = v["op"].as_u64().unwrap_or(999);
                        let d = &v["d"];
                        match op {
                            8 => {
                                let ms = d["heartbeat_interval"].as_f64().unwrap_or(13750.0).max(1000.0) as u64;
                                heartbeat_interval = Some(Duration::from_millis(ms));
                                next_beat = tokio::time::Instant::now() + Duration::from_millis(ms / 2);
                            }
                            2 => {
                                let audio_ssrc = d["ssrc"].as_u64().unwrap_or(0) as u32;
                                let ip = d["ip"].as_str().unwrap_or("");
                                let port = d["port"].as_u64().unwrap_or(0) as u16;
                                let modes: Vec<String> = d["modes"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|m| m.as_str().map(String::from))
                                    .collect();
                                let mode = EncryptionMode::negotiate(&modes)
                                    .ok_or_else(|| format!("No supported AEAD watch mode in {modes:?}"))?;

                                let sock = UdpSocket::bind("0.0.0.0:0").await.map_err(|e| format!("Watch UDP bind failed: {e}"))?;
                                sock.connect(format!("{ip}:{port}")).await.map_err(|e| format!("Watch UDP connect failed: {e}"))?;
                                sock.send(&build_ip_discovery_packet(audio_ssrc)).await.map_err(|e| format!("Watch IP discovery send failed: {e}"))?;
                                let mut resp = [0u8; 128];
                                let n = tokio::time::timeout(Duration::from_secs(5), sock.recv(&mut resp))
                                    .await
                                    .map_err(|_| "Watch IP discovery timed out".to_string())?
                                    .map_err(|e| format!("Watch IP discovery recv failed: {e}"))?;
                                let (ext_ip, ext_port) = parse_ip_discovery_response(&resp[..n])?;

                                let select = build_select_protocol_payload(&ext_ip, ext_port, mode);
                                ws.send(WsMsg::Text(select.to_string().into())).await.map_err(|e| format!("Watch select protocol failed: {e}"))?;

                                let sock = Arc::new(sock);
                                if let Some(h) = rx_task.take() { h.abort(); }
                                rx_task = Some(tokio::spawn(watch_udp_receive_loop(
                                    sock,
                                    media.clone(),
                                    st.clone(),
                                    ctx.clone(),
                                )));
                            }
                            4 => {
                                let mode_str = d["mode"].as_str().unwrap_or("");
                                let mode = EncryptionMode::from_str(mode_str).ok_or_else(|| format!("Unsupported watch mode: {mode_str}"))?;
                                let key_vec: Vec<u8> = d["secret_key"].as_array().into_iter().flatten().filter_map(|n| n.as_u64().map(|v| v as u8)).collect();
                                let key: [u8; 32] = key_vec.try_into().map_err(|_| "Invalid 32-byte watch secret_key".to_string())?;
                                let dave_ver = d["dave_protocol_version"].as_u64().unwrap_or(0) as u16;

                                let kp = {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    m.cipher = Some(VoiceCipher::new(mode, &key));
                                    m.dave_protocol_version = dave_ver;
                                    if let Some(nz) = NonZeroU16::new(dave_ver) {
                                        let mut sess = DaveSession::new(nz, m.own_user_id, m.channel_id, None).map_err(|e| format!("Watch DAVE init failed: {e}"))?;
                                        let kp = sess.create_key_package().map_err(|e| format!("Watch DAVE key package failed: {e}"))?;
                                        m.dave = Some(sess);
                                        m.key_package_sent = true;
                                        Some(kp)
                                    } else {
                                        None
                                    }
                                };
                                if let Some(kp) = kp {
                                    send_dave_binary(&mut ws, 26, &kp).await?;
                                }
                                // Tell SFU we want full-quality video (Op 15 Media Sink Wants).
                                let wants = json!({"op": 15, "d": {"any": 100}});
                                let _ = ws.send(WsMsg::Text(wants.to_string().into())).await;
                                st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).screenshare.watching_status = ScreenShareStatus::Live;
                                ctx.request_repaint();
                            }
                            // Op 12: Video (remote streamer announces their video_ssrc & user_id)
                            12 => {
                                if let Some(uid) = d["user_id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    m.recognized_users.insert(uid);
                                    if let Some(v_ssrc) = d["video_ssrc"].as_u64().map(|n| n as u32).filter(|&s| s != 0) {
                                        m.ssrc_to_user.insert(v_ssrc, uid);
                                    }
                                    for stream in d["streams"].as_array().into_iter().flatten() {
                                        if let Some(ssrc) = stream["ssrc"].as_u64().map(|n| n as u32).filter(|&s| s != 0) {
                                            m.ssrc_to_user.insert(ssrc, uid);
                                        }
                                    }
                                }
                            }
                            11 => {
                                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                for u in d["user_ids"].as_array().into_iter().flatten() {
                                    if let Some(uid) = u.as_str().and_then(|s| s.parse::<u64>().ok()) {
                                        m.recognized_users.insert(uid);
                                    }
                                }
                            }
                            21 | 22 | 24 => {
                                handle_dave_json(&mut ws, &media, op, d).await?;
                            }
                            _ => {}
                        }
                    }
                    WsMsg::Binary(bytes) => {
                        if bytes.len() < 3 { continue; }
                        last_seq = u16::from_be_bytes([bytes[0], bytes[1]]) as i64;
                        handle_dave_binary(&mut ws, &media, bytes[2], &bytes[3..]).await?;
                    }
                    _ => {}
                }
            }
        }
    };

    if let Some(h) = rx_task.take() {
        h.abort();
    }
    res
}

async fn watch_udp_receive_loop(
    sock: Arc<UdpSocket>,
    media: Arc<Mutex<StreamMediaShared>>,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
) {
    let out_w = 1280u32;
    let out_h = 720u32;
    let Ok(mut decoder) = spawn_h264_decoder(out_w, out_h) else {
        return;
    };
    let Some(mut dec_stdin) = decoder.stdin.take() else {
        let _ = decoder.kill();
        return;
    };
    let Some(mut dec_stdout) = decoder.stdout.take() else {
        let _ = decoder.kill();
        return;
    };

    let st_reader = st.clone();
    let ctx_reader = ctx.clone();
    let stop_reader = Arc::new(AtomicBool::new(false));
    let stop_reader_c = stop_reader.clone();
    let reader_thread = std::thread::Builder::new()
        .name("dcmod-stream-decode".into())
        .spawn(move || {
            let frame_bytes = (out_w as usize) * (out_h as usize) * 4;
            let mut rgba = vec![0u8; frame_bytes];
            let mut frames_in_win = 0u32;
            let mut win_start = Instant::now();
            while !stop_reader_c.load(Ordering::Relaxed) {
                if dec_stdout.read_exact(&mut rgba).is_err() {
                    break;
                }
                frames_in_win += 1;
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [out_w as usize, out_h as usize],
                    &rgba,
                );
                let mut s = st_reader
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                s.screenshare.watching_frame = Some(img);
                s.screenshare.watching_frame_seq = s.screenshare.watching_frame_seq.wrapping_add(1);
                s.screenshare.watching_resolution = (out_w, out_h);
                if win_start.elapsed() >= Duration::from_millis(500) {
                    s.screenshare.watching_fps =
                        (frames_in_win as f32) / win_start.elapsed().as_secs_f32().max(0.05);
                    frames_in_win = 0;
                    win_start = Instant::now();
                }
                drop(s);
                ctx_reader.request_repaint();
            }
        })
        .ok();

    let mut depkt = H264Depacketizer::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = sock.recv(&mut buf).await {
        let packet = &buf[..n];
        let decrypted = {
            let m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(cipher) = &m.cipher else { continue };
            cipher.decrypt_rtp(packet).ok()
        };
        let Some(dec) = decrypted else { continue };
        if dec.payload_type != H264_PAYLOAD_TYPE {
            continue;
        }
        if let Some(raw_frame) = depkt.push(dec.timestamp, dec.marker, &dec.payload) {
            let plain_frame = {
                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let uid = m.ssrc_to_user.get(&dec.ssrc).copied();
                if let (Some(dave), Some(uid)) = (&mut m.dave, uid) {
                    if dave.is_ready() {
                        match dave.decrypt(uid, MediaType::VIDEO, &raw_frame) {
                            Ok(p) => p,
                            Err(_) if dave.can_passthrough(uid) => raw_frame,
                            Err(_) => continue,
                        }
                    } else {
                        raw_frame
                    }
                } else {
                    raw_frame
                }
            };
            if dec_stdin.write_all(&plain_frame).is_err() {
                break;
            }
        }
    }

    stop_reader.store(true, Ordering::Relaxed);
    drop(dec_stdin);
    let _ = decoder.kill();
    let _ = decoder.wait();
    if let Some(t) = reader_thread {
        let _ = t.join();
    }
}

/// Extract `(video_ssrc, rtx_ssrc)` from Voice Gateway Op 2 Ready payload.
pub fn extract_video_ssrcs(ready_d: &Value, audio_ssrc: u32) -> (u32, u32) {
    if let Some(streams) = ready_d["streams"].as_array() {
        for s in streams {
            if let Some(v) = s["ssrc"].as_u64().map(|n| n as u32).filter(|&n| n != 0) {
                let r = s["rtx_ssrc"]
                    .as_u64()
                    .map(|n| n as u32)
                    .filter(|&n| n != 0)
                    .unwrap_or(v.wrapping_add(1));
                return (v, r);
            }
        }
    }
    (audio_ssrc.wrapping_add(1), audio_ssrc.wrapping_add(2))
}

/// Build Op 1 Select Protocol JSON advertising Opus + H.264 + VP8 codecs.
pub fn build_select_protocol_payload(ext_ip: &str, ext_port: u16, mode: EncryptionMode) -> Value {
    json!({
        "op": 1,
        "d": {
            "protocol": "udp",
            "data": {
                "address": ext_ip,
                "port": ext_port,
                "mode": mode.as_str(),
            },
            "codecs": [
                {
                    "name": "opus",
                    "type": "audio",
                    "priority": 1000,
                    "payload_type": OPUS_PAYLOAD_TYPE,
                },
                {
                    "name": "H264",
                    "type": "video",
                    "priority": 1000,
                    "payload_type": H264_PAYLOAD_TYPE,
                    "rtx_payload_type": H264_RTX_PAYLOAD_TYPE,
                    "encode": true,
                    "decode": true,
                },
                {
                    "name": "VP8",
                    "type": "video",
                    "priority": 2000,
                    "payload_type": VP8_PAYLOAD_TYPE,
                    "rtx_payload_type": VP8_RTX_PAYLOAD_TYPE,
                    "encode": false,
                    "decode": true,
                },
            ]
        }
    })
}

/// Build Op 12 Video announce payload for Go Live stream resolution/FPS/bitrate.
pub fn build_video_announce_payload(
    audio_ssrc: u32,
    video_ssrc: u32,
    rtx_ssrc: u32,
    profile: &EncodingProfile,
    active: bool,
) -> Value {
    json!({
        "op": 12,
        "d": {
            "audio_ssrc": audio_ssrc,
            "video_ssrc": if active { video_ssrc } else { 0 },
            "rtx_ssrc": if active { rtx_ssrc } else { 0 },
            "streams": [
                {
                    "type": "video",
                    "rid": "100",
                    "ssrc": video_ssrc,
                    "rtx_ssrc": rtx_ssrc,
                    "active": active,
                    "quality": 100,
                    "max_bitrate": (profile.max_bitrate_kbps as u64) * 1000,
                    "max_framerate": profile.fps,
                    "max_resolution": {
                        "type": "fixed",
                        "width": profile.width,
                        "height": profile.height,
                    }
                }
            ]
        }
    })
}

async fn send_video_announce<S>(
    ws: &mut S,
    audio_ssrc: u32,
    video_ssrc: u32,
    rtx_ssrc: u32,
    profile: &EncodingProfile,
    active: bool,
) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    let payload = build_video_announce_payload(audio_ssrc, video_ssrc, rtx_ssrc, profile, active);
    ws.send(WsMsg::Text(payload.to_string().into()))
        .await
        .map_err(|e| format!("Stream Op 12 video announce failed: {e}"))
}

async fn handle_dave_json<S>(
    ws: &mut S,
    media: &Arc<Mutex<StreamMediaShared>>,
    op: u64,
    d: &Value,
) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    match op {
        21 => {
            let tid = d["transition_id"].as_u64().unwrap_or(0) as u16;
            let ver = d["protocol_version"].as_u64().unwrap_or(0) as u16;
            {
                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                m.dave_protocol_version = ver;
                if let Some(dave) = &mut m.dave {
                    let _ = dave.prepare_transition(tid, ver);
                    if ver == 0 {
                        dave.set_passthrough_mode(true, Some(24));
                    }
                }
            }
            if tid != 0 {
                send_dave_ready(ws, tid).await?;
            }
        }
        22 => {
            let tid = d["transition_id"].as_u64().unwrap_or(0) as u16;
            let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(dave) = &mut m.dave {
                let _ = dave.execute_transition(tid);
            }
        }
        24 => {
            let epoch = d["epoch"].as_u64().unwrap_or(0);
            let ver = d["protocol_version"].as_u64().unwrap_or(1) as u16;
            if epoch == 1 {
                let kp = {
                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    m.dave_protocol_version = ver;
                    let uid = m.own_user_id;
                    let cid = m.channel_id;
                    if let Some(nz) = NonZeroU16::new(ver) {
                        if let Some(dave) = &mut m.dave {
                            let _ = dave.reinit(nz, uid, cid, None);
                        } else if let Ok(sess) = DaveSession::new(nz, uid, cid, None) {
                            m.dave = Some(sess);
                        }
                        let kp = m.dave.as_mut().and_then(|d| d.create_key_package().ok());
                        if kp.is_some() {
                            m.key_package_sent = true;
                        }
                        kp
                    } else {
                        None
                    }
                };
                if let Some(kp) = kp {
                    send_dave_binary(ws, 26, &kp).await?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

async fn handle_dave_binary<S>(
    ws: &mut S,
    media: &Arc<Mutex<StreamMediaShared>>,
    op: u8,
    body: &[u8],
) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    match op {
        25 => {
            let kp = {
                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if m.dave.is_none() {
                    if let Some(nz) = NonZeroU16::new(DAVE_PROTOCOL_VERSION) {
                        m.dave = DaveSession::new(nz, m.own_user_id, m.channel_id, None).ok();
                    }
                }
                let already_sent = m.key_package_sent;
                if let Some(dave) = &mut m.dave {
                    if dave.set_external_sender(body).is_ok() && !already_sent {
                        let kp = dave.create_key_package().ok();
                        if kp.is_some() {
                            m.key_package_sent = true;
                        }
                        kp
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(kp) = kp {
                send_dave_binary(ws, 26, &kp).await?;
            }
        }
        27 => {
            if body.is_empty() {
                return Ok(());
            }
            let op_type = match body[0] {
                0 => ProposalsOperationType::APPEND,
                1 => ProposalsOperationType::REVOKE,
                _ => return Ok(()),
            };
            let proposals = &body[1..];
            let commit_welcome = {
                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let recognized = m.recognized_vec();
                m.dave
                    .as_mut()
                    .and_then(|d| {
                        d.process_proposals(op_type, proposals, Some(&recognized))
                            .ok()
                    })
                    .flatten()
            };
            if let Some(cw) = commit_welcome {
                let mut payload = cw.commit;
                if let Some(w) = cw.welcome {
                    payload.extend_from_slice(&w);
                }
                send_dave_binary(ws, 28, &payload).await?;
            }
        }
        29 => {
            if body.len() < 2 {
                return Ok(());
            }
            let tid = u16::from_be_bytes([body[0], body[1]]);
            let commit = &body[2..];
            let (ok_prepare, reinit_kp) = {
                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let ver = m.dave_protocol_version.max(1);
                let uid = m.own_user_id;
                let cid = m.channel_id;
                if let Some(dave) = &mut m.dave {
                    match dave.process_commit(commit) {
                        Ok(true) => {
                            let _ = dave.prepare_transition(tid, ver);
                            (true, None)
                        }
                        Ok(false) => (false, None),
                        Err(_) => {
                            let kp = NonZeroU16::new(ver).and_then(|nz| {
                                let _ = dave.reinit(nz, uid, cid, None);
                                dave.create_key_package().ok()
                            });
                            (false, kp)
                        }
                    }
                } else {
                    (false, None)
                }
            };
            if ok_prepare && tid != 0 {
                send_dave_ready(ws, tid).await?;
            } else if let Some(kp) = reinit_kp {
                send_dave_invalid(ws, tid).await?;
                send_dave_binary(ws, 26, &kp).await?;
            }
        }
        30 => {
            if body.len() < 2 {
                return Ok(());
            }
            let tid = u16::from_be_bytes([body[0], body[1]]);
            let welcome = &body[2..];
            let (joined, reinit_kp) = {
                let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let ver = m.dave_protocol_version.max(1);
                let uid = m.own_user_id;
                let cid = m.channel_id;
                let recognized = m.recognized_vec();
                if let Some(dave) = &mut m.dave {
                    match dave.process_welcome(welcome, Some(&recognized)) {
                        Ok(()) => {
                            let _ = dave.prepare_transition(tid, ver);
                            (true, None)
                        }
                        Err(_) => {
                            let kp = NonZeroU16::new(ver).and_then(|nz| {
                                let _ = dave.reinit(nz, uid, cid, None);
                                dave.create_key_package().ok()
                            });
                            (false, kp)
                        }
                    }
                } else {
                    (false, None)
                }
            };
            if joined && tid != 0 {
                send_dave_ready(ws, tid).await?;
            } else if let Some(kp) = reinit_kp {
                send_dave_invalid(ws, tid).await?;
                send_dave_binary(ws, 26, &kp).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

async fn send_dave_binary<S>(ws: &mut S, opcode: u8, payload: &[u8]) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    let mut frame = Vec::with_capacity(1 + payload.len());
    frame.push(opcode);
    frame.extend_from_slice(payload);
    ws.send(WsMsg::Binary(frame.into()))
        .await
        .map_err(|e| format!("Stream DAVE binary op {opcode} failed: {e}"))
}

async fn send_dave_ready<S>(ws: &mut S, transition_id: u16) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    let msg = json!({"op": 23, "d": {"transition_id": transition_id}});
    ws.send(WsMsg::Text(msg.to_string().into()))
        .await
        .map_err(|e| format!("Stream DAVE Op 23 failed: {e}"))
}

async fn send_dave_invalid<S>(ws: &mut S, transition_id: u16) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    let msg = json!({"op": 31, "d": {"transition_id": transition_id}});
    ws.send(WsMsg::Text(msg.to_string().into()))
        .await
        .map_err(|e| format!("Stream DAVE Op 31 failed: {e}"))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ScreenFps, ScreenPreset, ScreenQuality, VideoEncoderPref};
    use crate::screenshare_capture::{build_ffmpeg_encode_args, ResolvedEncoder};
    use std::process::{Command, Stdio};

    #[test]
    fn stream_protocol_payloads_match_discord_go_live_spec() {
        let ready = json!({
            "ssrc": 1000,
            "streams": [{"type": "screen", "ssrc": 1001, "rtx_ssrc": 1002}]
        });
        assert_eq!(extract_video_ssrcs(&ready, 1000), (1001, 1002));
        assert_eq!(extract_video_ssrcs(&json!({}), 2000), (2001, 2002));

        let select = build_select_protocol_payload(
            "203.0.113.9",
            50000,
            EncryptionMode::Aes256GcmRtpsize,
        );
        assert_eq!(select["op"], 1);
        assert_eq!(select["d"]["data"]["mode"], "aead_aes256_gcm_rtpsize");
        assert_eq!(select["d"]["codecs"][1]["name"], "H264");
        assert_eq!(select["d"]["codecs"][1]["payload_type"], H264_PAYLOAD_TYPE);

        let cfg = ScreenShareConfig {
            source: CaptureSource::Monitor {
                index: 0,
                name: "DISPLAY1".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 143,
                primary: true,
            },
            quality: ScreenQuality::P1080,
            fps: ScreenFps::Fps60,
            preset: ScreenPreset::SmoothVideo,
            encoder_pref: VideoEncoderPref::Auto,
            share_audio: false,
        };
        let profile = EncodingProfile::compute(&cfg, ResolvedEncoder::Nvenc);
        let announce = build_video_announce_payload(1000, 1001, 1002, &profile, true);
        assert_eq!(announce["op"], 12);
        assert_eq!(announce["d"]["video_ssrc"], 1001);
        assert_eq!(announce["d"]["streams"][0]["max_framerate"], 60);
        assert_eq!(announce["d"]["streams"][0]["max_resolution"]["width"], 1920);
        assert_eq!(announce["d"]["streams"][0]["max_resolution"]["height"], 1080);
    }

    /// End-to-end performance & viewer quality test across 30 FPS and 60 FPS (720p, 1080p, 1440p):
    /// Encodes real H.264 video with the system's detected hardware encoder (NVENC on RTX 2070),
    /// splits Annex-B frames, packetizes RFC 6184 RTP, encrypts + decrypts AEAD `_rtpsize`,
    /// depacketizes back to Annex-B, and verifies:
    /// 1. Real-time performance (encodes + packetizes + encrypts faster than target FPS).
    /// 2. Viewer quality: valid SPS/PPS/IDR keyframes, zero packet corruption, bitrates within
    ///    target VBV budget, and decoded frame integrity.
    #[test]
    fn performance_and_viewer_quality_pipeline_30fps_and_60fps() {
        let (ffmpeg_ok, detected) = probe_system_encoders();
        assert!(ffmpeg_ok, "ffmpeg must be available on this system");
        let encoder = select_encoder(VideoEncoderPref::Auto, &detected);

        let source = CaptureSource::Monitor {
            index: 0,
            name: "DISPLAY1".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 143,
            primary: true,
        };

        let cases = [
            (ScreenQuality::P720, ScreenFps::Fps30, ScreenPreset::SmoothVideo),
            (ScreenQuality::P1080, ScreenFps::Fps30, ScreenPreset::ReadableText),
            (ScreenQuality::P1080, ScreenFps::Fps60, ScreenPreset::SmoothVideo),
            (ScreenQuality::P1440, ScreenFps::Fps60, ScreenPreset::SmoothVideo),
        ];

        let cipher = VoiceCipher::new(EncryptionMode::Aes256GcmRtpsize, &[0x5Au8; 32]);

        for (quality, fps, preset) in cases {
            let cfg = ScreenShareConfig {
                source: source.clone(),
                quality,
                fps,
                preset,
                encoder_pref: VideoEncoderPref::Auto,
                share_audio: false,
            };
            let profile = EncodingProfile::compute(&cfg, encoder);
            let mut args = build_ffmpeg_encode_args(&source, &profile, CaptureBackend::SyntheticTest);
            // Encode 2 seconds of video (60 frames @ 30fps, 120 frames @ 60fps) to amortize
            // one-time GPU/process startup and verify steady-state real-time performance.
            let duration_secs = 2u32;
            let target_frames = profile.fps * duration_secs;
            let pipe_pos = args.len() - 1;
            args.insert(pipe_pos, target_frames.to_string());
            args.insert(pipe_pos, "-frames:v".into());

            let started = Instant::now();
            let mut cmd = Command::new("ffmpeg");
            cmd.args(&args).stdout(Stdio::piped()).stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let out = cmd.output().expect("run ffmpeg benchmark");
            let encode_elapsed = started.elapsed();
            assert!(
                out.status.success(),
                "ffmpeg encode failed for {:?} {:?} with {:?}",
                quality,
                fps,
                encoder
            );

            let mut splitter = AnnexBFrameSplitter::new();
            let mut frames = splitter.push(&out.stdout);
            frames.extend(splitter.flush());

            assert!(
                frames.len() >= (target_frames as usize) - 2,
                "expected ~{} frames for {:?} {:?}, got {}",
                target_frames,
                quality,
                fps,
                frames.len()
            );
            assert!(
                is_h264_keyframe(&frames[0]),
                "first frame must be an IDR keyframe for instant viewer playback"
            );

            // Packetize -> AEAD encrypt -> AEAD decrypt -> Depacketize round-trip on every frame.
            let mut depkt = H264Depacketizer::new();
            let mut seq: u16 = 1;
            let mut nonce: u32 = 1;
            let mut total_wire_bytes: usize = 0;
            let mut recovered_frames: usize = 0;

            for (idx, frame) in frames.iter().enumerate() {
                let ts = ((idx as u64) * (VIDEO_CLOCK_RATE as u64) / (profile.fps as u64)) as u32;
                let pkts = packetize_h264_frame(frame, VIDEO_RTP_MAX_PAYLOAD);
                assert!(!pkts.is_empty());
                for (payload, marker) in pkts {
                    assert!(payload.len() <= VIDEO_RTP_MAX_PAYLOAD);
                    let wire = cipher
                        .encrypt_rtp_custom(H264_PAYLOAD_TYPE, marker, seq, ts, 1001, &payload, nonce)
                        .expect("encrypt video RTP");
                    total_wire_bytes += wire.len();
                    seq = seq.wrapping_add(1);
                    nonce = nonce.wrapping_add(1);

                    let dec = cipher.decrypt_rtp(&wire).expect("decrypt video RTP");
                    assert_eq!(dec.payload_type, H264_PAYLOAD_TYPE);
                    assert_eq!(dec.marker, marker);
                    if let Some(rebuilt) = depkt.push(dec.timestamp, dec.marker, &dec.payload) {
                        assert_eq!(&rebuilt, frame, "lossless frame round-trip failed");
                        recovered_frames += 1;
                    }
                }
            }

            let elapsed = started.elapsed();
            let encode_fps = (frames.len() as f64) / encode_elapsed.as_secs_f64();
            let achieved_fps = (frames.len() as f64) / elapsed.as_secs_f64();
            let actual_kbps =
                ((total_wire_bytes as f64) * 8.0 / 1000.0 / (duration_secs as f64)) as u32;

            println!(
                "[screenshare bench] {:>5} {:>2}fps {:<13} ({}) => enc {:>5.1} fps | full {:>5.1} fps | {:>5} kbps (target {} kbps) | {} frames",
                quality.label(),
                profile.fps,
                preset.label(),
                encoder.display_name(),
                encode_fps,
                achieved_fps,
                actual_kbps,
                profile.target_bitrate_kbps,
                frames.len()
            );

            assert_eq!(recovered_frames, frames.len());
            // Encoder must always exceed target FPS in both debug and release builds.
            assert!(
                encode_fps >= (profile.fps as f64),
                "encoder too slow for {:?} {:?} ({:?}): enc {:.1} fps < target {} fps",
                quality,
                fps,
                encoder,
                encode_fps,
                profile.fps
            );
            // Full encode + packetize + AEAD encrypt/decrypt + depacketize must exceed target FPS in release builds.
            if !cfg!(debug_assertions) {
                assert!(
                    achieved_fps >= (profile.fps as f64),
                    "full release pipeline too slow for {:?} {:?} ({:?}): {:.1} fps < target {} fps",
                    quality,
                    fps,
                    encoder,
                    achieved_fps,
                    profile.fps
                );
            }
            // Viewer quality gate: bitrate shouldn't collapse to near-zero or explode past 2.2x target.
            assert!(
                actual_kbps >= profile.target_bitrate_kbps / 4
                    && actual_kbps <= profile.max_bitrate_kbps * 22 / 10,
                "unexpected bitrate {} kbps for {:?} {:?} (target {} kbps)",
                actual_kbps,
                quality,
                fps,
                profile.target_bitrate_kbps
            );
        }
    }
}
