//! Discord Voice Gateway v8 + DAVE E2EE (`davey`) + UDP AEAD + Opus (`rusty-opus`) session manager.

use crate::logger;
use crate::model::{State, VoiceCmd, VoiceConnectionStatus, VoiceServerInfo};
use crate::voice_audio::{
    list_audio_devices, AudioControl, AudioEngine, PlaybackMixer, DISCORD_CHANNELS,
    DISCORD_SAMPLE_RATE, FRAME_INTERLEAVED_LEN, FRAME_SAMPLES_PER_CH,
};
use crate::voice_crypto::{
    build_ip_discovery_packet, parse_ip_discovery_response, EncryptionMode, VoiceCipher,
};
use davey::{
    DaveSession, MediaType, ProposalsOperationType, DAVE_PROTOCOL_VERSION, OPUS_SILENCE_PACKET,
};
use eframe::egui;
use futures_util::{SinkExt, StreamExt};
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMsg};

const VOICE_GATEWAY_VERSION: u8 = 8;

/// Supervises voice connections, audio device enumeration, and live mute/deaf/config updates.
pub async fn run_voice_manager(
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    mut rx: mpsc::UnboundedReceiver<VoiceCmd>,
) {
    let mixer = Arc::new(Mutex::new(PlaybackMixer::default()));
    let (init_gain, init_vol, init_vad, mut active_in_dev, mut active_out_dev) = {
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (ins, outs) = list_audio_devices();
        s.voice.input_devices = ins;
        s.voice.output_devices = outs;
        mixer
            .lock()
            .unwrap()
            .load_user_prefs(&s.settings.voice_user_volumes, &s.settings.voice_user_muted);
        (
            s.settings.voice_input_gain,
            s.settings.voice_output_volume,
            s.settings.voice_vad_threshold,
            s.settings.voice_input_device.clone(),
            s.settings.voice_output_device.clone(),
        )
    };
    ctx.request_repaint();

    let control = Arc::new(AudioControl::new(init_gain, init_vol, init_vad));
    let mut active_task: Option<JoinHandle<()>> = None;
    let mut active_info: Option<VoiceServerInfo> = None;

    while let Some(cmd) = rx.recv().await {
        match cmd {
            VoiceCmd::RefreshDevices => {
                let (ins, outs) = list_audio_devices();
                let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                s.voice.input_devices = ins;
                s.voice.output_devices = outs;
                ctx.request_repaint();
            }
            VoiceCmd::SetMute(muted) => {
                control.muted.store(muted, Ordering::Relaxed);
                st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).voice.self_mute = muted;
                ctx.request_repaint();
            }
            VoiceCmd::SetDeaf(deafened) => {
                control.deafened.store(deafened, Ordering::Relaxed);
                let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                s.voice.self_deaf = deafened;
                if deafened {
                    s.voice.self_mute = true;
                    control.muted.store(true, Ordering::Relaxed);
                }
                ctx.request_repaint();
            }
            VoiceCmd::SetUserVolume { user_id, volume } => {
                if let Ok(uid) = user_id.parse::<u64>() {
                    mixer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_user_volume(uid, volume);
                }
            }
            VoiceCmd::SetUserLocalMute { user_id, muted } => {
                if let Ok(uid) = user_id.parse::<u64>() {
                    mixer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_user_muted(uid, muted);
                }
            }
            VoiceCmd::SetAudioConfig {
                input_device,
                output_device,
                input_gain,
                output_volume,
                vad_threshold,
            } => {
                let device_changed =
                    active_in_dev != input_device || active_out_dev != output_device;
                active_in_dev = input_device;
                active_out_dev = output_device;
                control.set_config(input_gain, output_volume, vad_threshold);
                // If audio device changed while connected, restart the voice session cleanly.
                if device_changed {
                    if let Some(info) = active_info.clone() {
                        if let Some(h) = active_task.take() {
                            h.abort();
                        }
                        let st2 = st.clone();
                        let ctx2 = ctx.clone();
                        let ctrl2 = control.clone();
                        let mix2 = mixer.clone();
                        active_task = Some(tokio::spawn(async move {
                            run_voice_session(info, st2, ctx2, ctrl2, mix2).await;
                        }));
                    }
                }
            }
            VoiceCmd::Disconnect => {
                if let Some(h) = active_task.take() {
                    h.abort();
                }
                active_info = None;
                logger::info("voice", "disconnected from voice channel");
                let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                s.voice.status = VoiceConnectionStatus::Disconnected;
                s.voice.dave_active = false;
                s.voice.dave_privacy_code = None;
                s.voice.ping_ms = None;
                s.voice.input_level = 0.0;
                s.voice.speaking_users.clear();
                ctx.request_repaint();
            }
            VoiceCmd::Connect(info) => {
                if let Some(h) = active_task.take() {
                    h.abort();
                }
                logger::info(
                    "voice",
                    format!(
                        "connecting to voice channel {} ({})",
                        info.channel_id, info.endpoint
                    ),
                );
                active_info = Some(info.clone());
                let st2 = st.clone();
                let ctx2 = ctx.clone();
                let ctrl2 = control.clone();
                let mix2 = mixer.clone();
                active_task = Some(tokio::spawn(async move {
                    run_voice_session(info, st2, ctx2, ctrl2, mix2).await;
                }));
            }
        }
    }
    if let Some(h) = active_task.take() {
        h.abort();
    }
}

struct MediaShared {
    cipher: Option<VoiceCipher>,
    dave: Option<DaveSession>,
    ssrc_to_user: HashMap<u32, u64>,
    recognized_users: HashSet<u64>,
    own_ssrc: u32,
    own_user_id: u64,
    channel_id: u64,
    dave_protocol_version: u16,
    key_package_sent: bool,
}

impl MediaShared {
    fn new(own_user_id: u64, channel_id: u64) -> Self {
        let mut recognized_users = HashSet::new();
        recognized_users.insert(own_user_id);
        Self {
            cipher: None,
            dave: None,
            ssrc_to_user: HashMap::new(),
            recognized_users,
            own_ssrc: 0,
            own_user_id,
            channel_id,
            dave_protocol_version: 0,
            key_package_sent: false,
        }
    }

    fn recognized_vec(&self) -> Vec<u64> {
        self.recognized_users.iter().copied().collect()
    }
}

async fn run_voice_session(
    info: VoiceServerInfo,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    control: Arc<AudioControl>,
    mixer: Arc<Mutex<PlaybackMixer>>,
) {
    let err = run_voice_session_inner(info, st.clone(), ctx.clone(), control, mixer).await;
    if let Err(msg) = err {
        logger::error("voice", &msg);
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only overwrite status if we weren't intentionally disconnected.
        if s.voice.connected_channel_id.is_some() {
            s.voice.status = VoiceConnectionStatus::Error(msg.clone());
            s.set_toast(format!("Voice error: {msg}"));
        }
        s.voice.dave_active = false;
        s.voice.input_level = 0.0;
        ctx.request_repaint();
    }
}

async fn run_voice_session_inner(
    info: VoiceServerInfo,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    control: Arc<AudioControl>,
    mixer: Arc<Mutex<PlaybackMixer>>,
) -> Result<(), String> {
    {
        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.voice.status = VoiceConnectionStatus::Connecting;
        s.voice.dave_active = false;
        s.voice.dave_privacy_code = None;
        s.voice.ping_ms = None;
        control.muted.store(s.voice.self_mute, Ordering::Relaxed);
        control.deafened.store(s.voice.self_deaf, Ordering::Relaxed);
    }
    ctx.request_repaint();

    let clean_endpoint = info
        .endpoint
        .trim_start_matches("wss://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let ws_url = format!("wss://{clean_endpoint}/?v={VOICE_GATEWAY_VERSION}");
    let (mut ws, _) = connect_async(&ws_url)
        .await
        .map_err(|e| format!("Voice WS connect failed: {e}"))?;

    let own_user_id = info
        .user_id
        .parse::<u64>()
        .map_err(|_| "Invalid user snowflake".to_string())?;
    let channel_id_u64 = info
        .channel_id
        .parse::<u64>()
        .map_err(|_| "Invalid channel snowflake".to_string())?;

    // Send Op 0 Identify advertising Voice Gateway v8 + DAVE v1 support.
    let identify = json!({
        "op": 0,
        "d": {
            "server_id": info.guild_id,
            "user_id": info.user_id,
            "session_id": info.session_id,
            "token": info.token,
            "max_dave_protocol_version": DAVE_PROTOCOL_VERSION,
        }
    });
    ws.send(WsMsg::Text(identify.to_string().into()))
        .await
        .map_err(|e| format!("Voice identify failed: {e}"))?;

    let media = Arc::new(Mutex::new(MediaShared::new(own_user_id, channel_id_u64)));
    let (cap_tx, mut cap_rx) = mpsc::channel(32);

    // Start native WASAPI audio engine (mic capture + speaker playback).
    let (in_dev, out_dev) = {
        let s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            s.settings.voice_input_device.clone(),
            s.settings.voice_output_device.clone(),
        )
    };
    let audio_engine = AudioEngine::start(
        in_dev.as_deref(),
        out_dev.as_deref(),
        control.clone(),
        mixer.clone(),
        cap_tx,
    );
    if let Some(warn) = &audio_engine.input_warning {
        st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_toast(warn.clone());
    }
    if let Some(warn) = &audio_engine.output_warning {
        st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_toast(warn.clone());
    }

    let mut udp_socket: Option<Arc<UdpSocket>> = None;
    let mut rx_task: Option<JoinHandle<()>> = None;
    let mut encoder = OpusEncoder::new(
        DISCORD_SAMPLE_RATE as i32,
        DISCORD_CHANNELS,
        Application::Voip,
    )
    .map_err(|e| format!("Opus encoder init failed: {e:?}"))?;
    encoder.bitrate_bps = 64_000;

    let mut heartbeat_interval: Option<Duration> = None;
    let mut next_beat = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut last_seq: i64 = -1;
    let mut last_ping_sent: Option<(u64, Instant)> = None;
    let mut meter_tick = tokio::time::interval(Duration::from_millis(60));

    let mut rtp_seq: u16 = 0;
    let mut rtp_timestamp: u32 = 0;
    let mut nonce_counter: u32 = 1;
    let mut speaking_sent = false;
    let mut silence_frames_remaining: u8 = 0;
    let mut opus_buf = [0u8; 1500];

    let session_result: Result<(), String> = loop {
        tokio::select! {
            _ = meter_tick.tick() => {
                let lvl = control.input_level();
                let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if (s.voice.input_level - lvl).abs() > 0.015 {
                    s.voice.input_level = lvl;
                    ctx.request_repaint();
                }
            }
            _ = tokio::time::sleep_until(next_beat), if heartbeat_interval.is_some() => {
                let nonce = now_millis();
                last_ping_sent = Some((nonce, Instant::now()));
                let hb = json!({
                    "op": 3,
                    "d": {
                        "t": nonce,
                        "seq_ack": last_seq,
                    }
                });
                if let Err(e) = ws.send(WsMsg::Text(hb.to_string().into())).await {
                    break Err(format!("Voice heartbeat failed: {e}"));
                }
                next_beat = tokio::time::Instant::now() + heartbeat_interval.unwrap();
            }
            Some(frame) = cap_rx.recv() => {
                let Some(sock) = &udp_socket else {
                    continue;
                };
                let ready_to_send = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner).cipher.is_some();
                if !ready_to_send {
                    continue;
                }

                if frame.voice_active {
                    if !speaking_sent {
                        speaking_sent = true;
                        let ssrc = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner).own_ssrc;
                        let spk = json!({"op": 5, "d": {"speaking": 1, "delay": 0, "ssrc": ssrc}});
                        let _ = ws.send(WsMsg::Text(spk.to_string().into())).await;
                    }
                    silence_frames_remaining = 5;
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).voice.speaking_users.insert(info.user_id.clone(), Instant::now());

                    if let Ok(len) = encoder.encode(&frame.pcm, FRAME_SAMPLES_PER_CH, &mut opus_buf) {
                        if let Some(pkt) = build_outbound_packet(
                            &media,
                            &opus_buf[..len],
                            rtp_seq,
                            rtp_timestamp,
                            nonce_counter,
                        ) {
                            let _ = sock.send(&pkt).await;
                            rtp_seq = rtp_seq.wrapping_add(1);
                            rtp_timestamp = rtp_timestamp.wrapping_add(FRAME_SAMPLES_PER_CH as u32);
                            nonce_counter = nonce_counter.wrapping_add(1);
                        }
                    }
                } else if silence_frames_remaining > 0 {
                    silence_frames_remaining -= 1;
                    if let Some(pkt) = build_outbound_packet(
                        &media,
                        &OPUS_SILENCE_PACKET,
                        rtp_seq,
                        rtp_timestamp,
                        nonce_counter,
                    ) {
                        let _ = sock.send(&pkt).await;
                        rtp_seq = rtp_seq.wrapping_add(1);
                        rtp_timestamp = rtp_timestamp.wrapping_add(FRAME_SAMPLES_PER_CH as u32);
                        nonce_counter = nonce_counter.wrapping_add(1);
                    }
                    if silence_frames_remaining == 0 && speaking_sent {
                        speaking_sent = false;
                        let ssrc = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner).own_ssrc;
                        let spk = json!({"op": 5, "d": {"speaking": 0, "delay": 0, "ssrc": ssrc}});
                        let _ = ws.send(WsMsg::Text(spk.to_string().into())).await;
                    }
                }
            }
            msg = ws.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => break Err(format!("Voice WS error: {e}")),
                    None => break Err("Voice WS closed".into()),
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
                            // Op 6: Heartbeat ACK
                            6 => {
                                let ack_t = d["t"].as_u64().or_else(|| d.as_u64());
                                if let (Some(t), Some((sent_t, at))) = (ack_t, last_ping_sent) {
                                    if t == sent_t {
                                        st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).voice.ping_ms = Some(at.elapsed().as_millis() as u32);
                                        ctx.request_repaint();
                                    }
                                }
                            }
                            // Op 2: Ready -> UDP IP discovery + Select Protocol (Op 1)
                            2 => {
                                let ssrc = d["ssrc"].as_u64().unwrap_or(0) as u32;
                                let ip = d["ip"].as_str().unwrap_or("");
                                let port = d["port"].as_u64().unwrap_or(0) as u16;
                                let modes: Vec<String> = d["modes"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|m| m.as_str().map(String::from))
                                    .collect();
                                let mode = EncryptionMode::negotiate(&modes)
                                    .ok_or_else(|| format!("No supported AEAD voice mode in {modes:?}"))?;

                                media.lock().unwrap_or_else(std::sync::PoisonError::into_inner).own_ssrc = ssrc;
                                let sock = UdpSocket::bind("0.0.0.0:0")
                                    .await
                                    .map_err(|e| format!("UDP bind failed: {e}"))?;
                                sock.connect(format!("{ip}:{port}"))
                                    .await
                                    .map_err(|e| format!("UDP connect failed: {e}"))?;

                                // Perform 74-byte UDP IP Discovery.
                                let req = build_ip_discovery_packet(ssrc);
                                sock.send(&req)
                                    .await
                                    .map_err(|e| format!("IP discovery send failed: {e}"))?;
                                let mut resp = [0u8; 128];
                                let n = tokio::time::timeout(Duration::from_secs(5), sock.recv(&mut resp))
                                    .await
                                    .map_err(|_| "IP discovery timed out".to_string())?
                                    .map_err(|e| format!("IP discovery recv failed: {e}"))?;
                                let (ext_ip, ext_port) = parse_ip_discovery_response(&resp[..n])?;

                                let select = json!({
                                    "op": 1,
                                    "d": {
                                        "protocol": "udp",
                                        "data": {
                                            "address": ext_ip,
                                            "port": ext_port,
                                            "mode": mode.as_str(),
                                        }
                                    }
                                });
                                ws.send(WsMsg::Text(select.to_string().into()))
                                    .await
                                    .map_err(|e| format!("Select protocol failed: {e}"))?;

                                let sock = Arc::new(sock);
                                udp_socket = Some(sock.clone());
                                if let Some(h) = rx_task.take() {
                                    h.abort();
                                }
                                rx_task = Some(tokio::spawn(udp_receive_loop(
                                    sock,
                                    media.clone(),
                                    mixer.clone(),
                                    st.clone(),
                                    ctx.clone(),
                                )));
                            }
                            // Op 4: Session Description -> install AEAD cipher & DAVE session
                            4 => {
                                let mode_str = d["mode"].as_str().unwrap_or("");
                                let mode = EncryptionMode::from_str(mode_str)
                                    .ok_or_else(|| format!("Unsupported selected mode: {mode_str}"))?;
                                let key_vec: Vec<u8> = d["secret_key"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|n| n.as_u64().map(|v| v as u8))
                                    .collect();
                                let key: [u8; 32] = key_vec
                                    .try_into()
                                    .map_err(|_| "Invalid 32-byte voice secret_key".to_string())?;
                                let dave_ver = d["dave_protocol_version"].as_u64().unwrap_or(0) as u16;

                                let kp_to_send = {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    m.cipher = Some(VoiceCipher::new(mode, &key));
                                    m.dave_protocol_version = dave_ver;
                                    if let Some(nz) = NonZeroU16::new(dave_ver) {
                                        let mut sess = DaveSession::new(nz, m.own_user_id, m.channel_id, None)
                                            .map_err(|e| format!("DAVE init failed: {e}"))?;
                                        let kp = sess
                                            .create_key_package()
                                            .map_err(|e| format!("DAVE key package failed: {e}"))?;
                                        m.dave = Some(sess);
                                        m.key_package_sent = true;
                                        Some(kp)
                                    } else {
                                        m.dave = None;
                                        m.key_package_sent = false;
                                        None
                                    }
                                };
                                if let Some(kp) = kp_to_send {
                                    send_dave_binary(&mut ws, 26, &kp).await?;
                                }
                                {
                                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    s.voice.status = VoiceConnectionStatus::Connected;
                                    s.voice.dave_active = dave_ver > 0;
                                }
                                logger::info(
                                    "voice",
                                    format!("session ready: mode={} dave_ver={}", mode.as_str(), dave_ver),
                                );
                                ctx.request_repaint();
                            }
                            // Op 5: Speaking -> map ssrc -> user_id & flash speaking ring
                            5 => {
                                if let (Some(uid_str), Some(ssrc)) =
                                    (d["user_id"].as_str(), d["ssrc"].as_u64().map(|n| n as u32))
                                {
                                    if let Ok(uid_u64) = uid_str.parse::<u64>() {
                                        let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                        m.ssrc_to_user.insert(ssrc, uid_u64);
                                        m.recognized_users.insert(uid_u64);
                                        mixer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_ssrc_user(ssrc, uid_u64);
                                    }
                                    let speaking_bits = d["speaking"].as_u64().unwrap_or(0);
                                    if speaking_bits != 0 {
                                        st.lock()
                                            .unwrap()
                                            .voice
                                            .speaking_users
                                            .insert(uid_str.to_string(), Instant::now());
                                        ctx.request_repaint();
                                    }
                                }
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
                            // Op 13: Client Disconnect -> remove user from recognized set + mixer
                            13 => {
                                if let Some(uid) = d["user_id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    m.recognized_users.remove(&uid);
                                    let drop_ssrcs: Vec<u32> = m
                                        .ssrc_to_user
                                        .iter()
                                        .filter_map(|(&ssrc, &u)| (u == uid).then_some(ssrc))
                                        .collect();
                                    for ssrc in drop_ssrcs {
                                        m.ssrc_to_user.remove(&ssrc);
                                        mixer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(ssrc);
                                    }
                                }
                            }
                            // Op 21: DAVE Prepare Transition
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
                                    send_dave_ready(&mut ws, tid).await?;
                                }
                                update_dave_ui_status(&media, &st, &ctx);
                            }
                            // Op 22: DAVE Execute Transition
                            22 => {
                                let tid = d["transition_id"].as_u64().unwrap_or(0) as u16;
                                {
                                    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if let Some(dave) = &mut m.dave {
                                        let _ = dave.execute_transition(tid);
                                    }
                                }
                                update_dave_ui_status(&media, &st, &ctx);
                            }
                            // Op 24: DAVE Prepare Epoch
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
                                        send_dave_binary(&mut ws, 26, &kp).await?;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    // Binary frames: DAVE MLS Opcodes 25, 27, 29, 30
                    // Layout: [seq_hi, seq_lo, opcode, payload..]
                    WsMsg::Binary(bytes) => {
                        if bytes.len() < 3 {
                            continue;
                        }
                        let seq = u16::from_be_bytes([bytes[0], bytes[1]]) as i64;
                        last_seq = seq;
                        let op = bytes[2];
                        let body = &bytes[3..];
                        handle_dave_binary(&mut ws, &media, &st, &ctx, op, body).await?;
                    }
                    _ => {}
                }
            }
        }
    };

    if let Some(h) = rx_task.take() {
        h.abort();
    }
    drop(audio_engine);
    session_result
}

async fn handle_dave_binary<S>(
    ws: &mut S,
    media: &Arc<Mutex<MediaShared>>,
    st: &Arc<Mutex<State>>,
    ctx: &egui::Context,
    op: u8,
    body: &[u8],
) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    match op {
        // Op 25: External Sender Package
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
        // Op 27: MLS Proposals -> [op_type (1B), proposals..]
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
        // Op 29: Announce Commit Transition -> [transition_id (2B BE), commit..]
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
            if ok_prepare {
                if tid != 0 {
                    send_dave_ready(ws, tid).await?;
                }
                update_dave_ui_status(media, st, ctx);
            } else if let Some(kp) = reinit_kp {
                send_dave_invalid(ws, tid).await?;
                send_dave_binary(ws, 26, &kp).await?;
            }
        }
        // Op 30: MLS Welcome -> [transition_id (2B BE), welcome..]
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
            if joined {
                if tid != 0 {
                    send_dave_ready(ws, tid).await?;
                }
                update_dave_ui_status(media, st, ctx);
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
        .map_err(|e| format!("DAVE binary op {opcode} send failed: {e}"))
}

async fn send_dave_ready<S>(ws: &mut S, transition_id: u16) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    let msg = json!({"op": 23, "d": {"transition_id": transition_id}});
    ws.send(WsMsg::Text(msg.to_string().into()))
        .await
        .map_err(|e| format!("DAVE Op 23 send failed: {e}"))
}

async fn send_dave_invalid<S>(ws: &mut S, transition_id: u16) -> Result<(), String>
where
    S: SinkExt<WsMsg> + Unpin,
    S::Error: std::fmt::Display,
{
    let msg = json!({"op": 31, "d": {"transition_id": transition_id}});
    ws.send(WsMsg::Text(msg.to_string().into()))
        .await
        .map_err(|e| format!("DAVE Op 31 send failed: {e}"))
}

fn update_dave_ui_status(
    media: &Arc<Mutex<MediaShared>>,
    st: &Arc<Mutex<State>>,
    ctx: &egui::Context,
) {
    let (active, code) = {
        let m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match &m.dave {
            Some(d) => (
                d.is_ready() || d.can_encrypt(),
                d.voice_privacy_code().map(String::from),
            ),
            None => (false, None),
        }
    };
    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    s.voice.dave_active = active;
    s.voice.dave_privacy_code = code;
    ctx.request_repaint();
}

fn build_outbound_packet(
    media: &Arc<Mutex<MediaShared>>,
    opus_frame: &[u8],
    seq: u16,
    timestamp: u32,
    nonce_counter: u32,
) -> Option<Vec<u8>> {
    let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let ssrc = m.own_ssrc;
    let payload_owned: Vec<u8> = if let Some(dave) = &mut m.dave {
        if dave.can_encrypt() && opus_frame != OPUS_SILENCE_PACKET {
            match dave.encrypt_opus(opus_frame) {
                Ok(cow) => cow.into_owned(),
                Err(_) => return None,
            }
        } else {
            opus_frame.to_vec()
        }
    } else {
        opus_frame.to_vec()
    };
    m.cipher
        .as_ref()?
        .encrypt_rtp(seq, timestamp, ssrc, &payload_owned, nonce_counter)
        .ok()
}

async fn udp_receive_loop(
    sock: Arc<UdpSocket>,
    media: Arc<Mutex<MediaShared>>,
    mixer: Arc<Mutex<PlaybackMixer>>,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
) {
    let mut buf = [0u8; 4096];
    let mut decoders: HashMap<u32, OpusDecoder> = HashMap::new();
    let mut pcm_out = vec![0.0f32; FRAME_INTERLEAVED_LEN * 2];

    while let Ok(n) = sock.recv(&mut buf).await {
        let packet = &buf[..n];
        let (ssrc, user_id, opus_bytes) = {
            let mut m = media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(cipher) = &m.cipher else {
                continue;
            };
            let Ok(dec) = cipher.decrypt_rtp(packet) else {
                continue;
            };
            let user_id = m.ssrc_to_user.get(&dec.ssrc).copied();
            let opus = if dec.payload.as_slice() == OPUS_SILENCE_PACKET {
                continue;
            } else if let (Some(dave), Some(uid)) = (&mut m.dave, user_id) {
                if dave.is_ready() {
                    match dave.decrypt(uid, MediaType::AUDIO, &dec.payload) {
                        Ok(plain) => plain,
                        Err(_) => {
                            if dave.can_passthrough(uid) {
                                dec.payload
                            } else {
                                continue;
                            }
                        }
                    }
                } else {
                    dec.payload
                }
            } else {
                dec.payload
            };
            (dec.ssrc, user_id, opus)
        };

        let decoder = match decoders.entry(ssrc) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                match OpusDecoder::new(DISCORD_SAMPLE_RATE as i32, DISCORD_CHANNELS) {
                    Ok(d) => v.insert(d),
                    Err(_) => continue,
                }
            }
        };

        if let Ok(frames_decoded) =
            decoder.decode(&opus_bytes, FRAME_SAMPLES_PER_CH * 2, &mut pcm_out)
        {
            let sample_count = frames_decoded * DISCORD_CHANNELS;
            if sample_count > 0 && sample_count <= pcm_out.len() {
                mixer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(ssrc, &pcm_out[..sample_count]);
                if let Some(uid) = user_id {
                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    s.voice
                        .speaking_users
                        .insert(uid.to_string(), Instant::now());
                    ctx.request_repaint();
                }
            }
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
