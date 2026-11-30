//! Native Windows WASAPI audio capture, linear resampling, VAD, and per-SSRC playback mixer
//! built on `cpal 0.18`. Operates internally at Discord's canonical 48 kHz stereo 20 ms frames.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub const DISCORD_SAMPLE_RATE: u32 = 48_000;
pub const DISCORD_CHANNELS: usize = 2;
pub const FRAME_SAMPLES_PER_CH: usize = 960; // 20 ms at 48 kHz
pub const FRAME_INTERLEAVED_LEN: usize = FRAME_SAMPLES_PER_CH * DISCORD_CHANNELS; // 1920 f32s
const MAX_JITTER_SAMPLES: usize = DISCORD_SAMPLE_RATE as usize * DISCORD_CHANNELS / 2; // 500 ms cap per SSRC

/// Shared lock-free / atomic controls updated live from the UI without rebuilding streams.
pub struct AudioControl {
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub input_gain_bits: AtomicU32,
    pub output_volume_bits: AtomicU32,
    pub vad_threshold_bits: AtomicU32,
    pub input_level_bits: AtomicU32,
}

impl AudioControl {
    pub fn new(input_gain: f32, output_volume: f32, vad_threshold: f32) -> Self {
        Self {
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            input_gain_bits: AtomicU32::new(input_gain.clamp(0.0, 2.5).to_bits()),
            output_volume_bits: AtomicU32::new(output_volume.clamp(0.0, 2.5).to_bits()),
            vad_threshold_bits: AtomicU32::new(vad_threshold.clamp(0.001, 0.25).to_bits()),
            input_level_bits: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    pub fn input_gain(&self) -> f32 {
        f32::from_bits(self.input_gain_bits.load(Ordering::Relaxed))
    }

    pub fn output_volume(&self) -> f32 {
        f32::from_bits(self.output_volume_bits.load(Ordering::Relaxed))
    }

    pub fn vad_threshold(&self) -> f32 {
        f32::from_bits(self.vad_threshold_bits.load(Ordering::Relaxed))
    }

    pub fn input_level(&self) -> f32 {
        f32::from_bits(self.input_level_bits.load(Ordering::Relaxed))
    }

    pub fn set_config(&self, gain: f32, vol: f32, vad: f32) {
        self.input_gain_bits
            .store(gain.clamp(0.0, 2.5).to_bits(), Ordering::Relaxed);
        self.output_volume_bits
            .store(vol.clamp(0.0, 2.5).to_bits(), Ordering::Relaxed);
        self.vad_threshold_bits
            .store(vad.clamp(0.001, 0.25).to_bits(), Ordering::Relaxed);
    }
}

/// One 20 ms 48 kHz stereo PCM frame captured from the user's microphone.
pub struct CapturedFrame {
    pub pcm: Vec<f32>,
    pub voice_active: bool,
}

/// Per-SSRC jitter buffers mixed into the WASAPI playback stream.
#[derive(Default)]
pub struct PlaybackMixer {
    streams: HashMap<u32, VecDeque<f32>>,
    ssrc_to_user: HashMap<u32, u64>,
    user_volumes: HashMap<u64, f32>,
    user_muted: HashSet<u64>,
}

impl PlaybackMixer {
    pub fn set_ssrc_user(&mut self, ssrc: u32, user_id: u64) {
        self.ssrc_to_user.insert(ssrc, user_id);
    }

    pub fn set_user_volume(&mut self, user_id: u64, volume: f32) {
        self.user_volumes.insert(user_id, volume.clamp(0.0, 2.0));
    }

    pub fn set_user_muted(&mut self, user_id: u64, muted: bool) {
        if muted {
            self.user_muted.insert(user_id);
        } else {
            self.user_muted.remove(&user_id);
        }
    }

    /// Replace user preferences, ignoring keys that are not numeric user IDs.
    pub fn load_user_prefs(&mut self, volumes: &HashMap<String, f32>, muted: &HashSet<String>) {
        self.user_volumes.clear();
        self.user_muted.clear();
        for (user_id, &volume) in volumes {
            if let Ok(user_id) = user_id.parse() {
                self.set_user_volume(user_id, volume);
            }
        }
        for user_id in muted {
            if let Ok(user_id) = user_id.parse() {
                self.set_user_muted(user_id, true);
            }
        }
    }

    /// Push decoded 48 kHz stereo interleaved f32 samples for one speaker SSRC.
    pub fn push(&mut self, ssrc: u32, samples: &[f32]) {
        let buf = self.streams.entry(ssrc).or_default();
        buf.extend(samples.iter().copied());
        if buf.len() > MAX_JITTER_SAMPLES {
            let excess = buf.len() - MAX_JITTER_SAMPLES;
            buf.drain(..excess);
        }
    }

    /// Remove a disconnected SSRC buffer.
    pub fn remove(&mut self, ssrc: u32) {
        self.streams.remove(&ssrc);
        self.ssrc_to_user.remove(&ssrc);
    }

    /// Pop and sum `frames` stereo frames (at 48 kHz) across all active speakers,
    /// applying soft clipping and `volume`.
    pub fn mix_stereo_48k(&mut self, frames: usize, volume: f32, out: &mut Vec<f32>) {
        let len = frames * 2;
        out.clear();
        out.resize(len, 0.0);
        self.streams.retain(|_, q| !q.is_empty());
        for (ssrc, q) in &mut self.streams {
            let gain = self.ssrc_to_user.get(ssrc).map_or(1.0, |user_id| {
                if self.user_muted.contains(user_id) {
                    0.0
                } else {
                    self.user_volumes.get(user_id).copied().unwrap_or(1.0)
                }
            });
            let avail = q.len().min(len);
            for sample in out.iter_mut().take(avail) {
                if let Some(s) = q.pop_front() {
                    *sample += s * gain;
                }
            }
        }
        for s in out.iter_mut() {
            let v = *s * volume;
            *s = if v.abs() > 0.95 { v.tanh() } else { v };
        }
    }
}

/// List available WASAPI input (microphone) and output (speaker/headphone) device names.
pub fn list_audio_devices() -> (Vec<String>, Vec<String>) {
    let host = cpal::default_host();
    let inputs = host
        .input_devices()
        .ok()
        .map(|devs| {
            devs.filter_map(|d| d.description().ok().map(|desc| desc.name().to_string()))
                .collect()
        })
        .unwrap_or_default();
    let outputs = host
        .output_devices()
        .ok()
        .map(|devs| {
            devs.filter_map(|d| d.description().ok().map(|desc| desc.name().to_string()))
                .collect()
        })
        .unwrap_or_default();
    (inputs, outputs)
}

/// Active audio streams; dropping this struct cleanly stops both WASAPI streams.
pub struct AudioEngine {
    _input_stream: Option<Stream>,
    _output_stream: Option<Stream>,
    pub input_warning: Option<String>,
    pub output_warning: Option<String>,
}

impl AudioEngine {
    pub fn start(
        input_name: Option<&str>,
        output_name: Option<&str>,
        control: Arc<AudioControl>,
        mixer: Arc<Mutex<PlaybackMixer>>,
        capture_tx: mpsc::Sender<CapturedFrame>,
    ) -> Self {
        let host = cpal::default_host();

        let (input_stream, input_warning) =
            match start_capture(&host, input_name, control.clone(), capture_tx) {
                Ok(s) => (Some(s), None),
                Err(e) => (None, Some(e)),
            };
        let (output_stream, output_warning) =
            match start_playback(&host, output_name, control, mixer) {
                Ok(s) => (Some(s), None),
                Err(e) => (None, Some(e)),
            };

        Self {
            _input_stream: input_stream,
            _output_stream: output_stream,
            input_warning,
            output_warning,
        }
    }
}

fn find_input_device(host: &cpal::Host, name: Option<&str>) -> Option<cpal::Device> {
    if let Some(target) = name {
        if let Ok(mut devs) = host.input_devices() {
            if let Some(found) = devs.find(|d| {
                d.description()
                    .ok()
                    .is_some_and(|desc| desc.name() == target)
            }) {
                return Some(found);
            }
        }
    }
    host.default_input_device()
}

fn find_output_device(host: &cpal::Host, name: Option<&str>) -> Option<cpal::Device> {
    if let Some(target) = name {
        if let Ok(mut devs) = host.output_devices() {
            if let Some(found) = devs.find(|d| {
                d.description()
                    .ok()
                    .is_some_and(|desc| desc.name() == target)
            }) {
                return Some(found);
            }
        }
    }
    host.default_output_device()
}

struct CaptureAccumulator {
    src_rate: u32,
    src_channels: usize,
    pending_48k: Vec<f32>,
    hangover_frames: u8,
}

impl CaptureAccumulator {
    fn new(src_rate: u32, src_channels: usize) -> Self {
        Self {
            src_rate: src_rate.max(8_000),
            src_channels: src_channels.max(1),
            pending_48k: Vec::with_capacity(FRAME_INTERLEAVED_LEN * 2),
            hangover_frames: 0,
        }
    }

    fn push_interleaved_f32(
        &mut self,
        data: &[f32],
        control: &AudioControl,
        tx: &mpsc::Sender<CapturedFrame>,
    ) {
        let gain = control.input_gain();
        let stereo_src = to_stereo_f32(data, self.src_channels, gain);
        if self.src_rate == DISCORD_SAMPLE_RATE {
            self.pending_48k.extend_from_slice(&stereo_src);
        } else {
            resample_stereo_linear(
                &stereo_src,
                self.src_rate,
                DISCORD_SAMPLE_RATE,
                &mut self.pending_48k,
            );
        }

        while self.pending_48k.len() >= FRAME_INTERLEAVED_LEN {
            let frame: Vec<f32> = self.pending_48k.drain(..FRAME_INTERLEAVED_LEN).collect();
            let rms = frame_rms(&frame);
            control
                .input_level_bits
                .store((rms * 4.0).min(1.0).to_bits(), Ordering::Relaxed);
            let muted =
                control.muted.load(Ordering::Relaxed) || control.deafened.load(Ordering::Relaxed);
            let vad_thresh = control.vad_threshold();
            let active = if muted {
                self.hangover_frames = 0;
                false
            } else if rms >= vad_thresh {
                self.hangover_frames = 14; // ~280 ms hangover
                true
            } else if self.hangover_frames > 0 {
                self.hangover_frames -= 1;
                true
            } else {
                false
            };
            let _ = tx.try_send(CapturedFrame {
                pcm: frame,
                voice_active: active,
            });
        }
    }
}

fn start_capture(
    host: &cpal::Host,
    device_name: Option<&str>,
    control: Arc<AudioControl>,
    tx: mpsc::Sender<CapturedFrame>,
) -> Result<Stream, String> {
    let device = find_input_device(host, device_name).ok_or("No microphone device found")?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("Mic config error: {e}"))?;
    let fmt = supported.sample_format();
    let cfg: StreamConfig = supported.into();
    let rate = cfg.sample_rate;
    let channels = cfg.channels as usize;

    let mut acc = CaptureAccumulator::new(rate, channels);
    let err_fn = |e| eprintln!("voice input error: {e}");
    let stream = match fmt {
        SampleFormat::F32 => device.build_input_stream(
            cfg,
            move |data: &[f32], _| acc.push_interleaved_f32(data, &control, &tx),
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            cfg,
            move |data: &[i16], _| {
                let f: Vec<f32> = data.iter().map(|&s| s as f32 / i16::MAX as f32).collect();
                acc.push_interleaved_f32(&f, &control, &tx);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            cfg,
            move |data: &[u16], _| {
                let f: Vec<f32> = data
                    .iter()
                    .map(|&s| (s as f32 - 32768.0) / 32768.0)
                    .collect();
                acc.push_interleaved_f32(&f, &control, &tx);
            },
            err_fn,
            None,
        ),
        other => return Err(format!("Unsupported mic sample format: {other:?}")),
    }
    .map_err(|e| format!("Mic stream build failed: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("Mic stream play failed: {e}"))?;
    Ok(stream)
}

fn start_playback(
    host: &cpal::Host,
    device_name: Option<&str>,
    control: Arc<AudioControl>,
    mixer: Arc<Mutex<PlaybackMixer>>,
) -> Result<Stream, String> {
    let device = find_output_device(host, device_name).ok_or("No output audio device found")?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("Speaker config error: {e}"))?;
    let fmt = supported.sample_format();
    let cfg: StreamConfig = supported.into();
    let dst_rate = cfg.sample_rate;
    let dst_channels = cfg.channels as usize;

    let mut mix_buf = Vec::with_capacity(4096);
    let mut resampled = Vec::with_capacity(4096);
    let err_fn = |e| eprintln!("voice output error: {e}");

    let stream = match fmt {
        SampleFormat::F32 => device.build_output_stream(
            cfg,
            move |out: &mut [f32], _| {
                fill_output_f32(
                    out,
                    dst_rate,
                    dst_channels,
                    &control,
                    &mixer,
                    &mut mix_buf,
                    &mut resampled,
                );
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            cfg,
            move |out: &mut [i16], _| {
                let mut tmp = vec![0.0f32; out.len()];
                fill_output_f32(
                    &mut tmp,
                    dst_rate,
                    dst_channels,
                    &control,
                    &mixer,
                    &mut mix_buf,
                    &mut resampled,
                );
                for (dst, &src) in out.iter_mut().zip(&tmp) {
                    *dst = (src.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                }
            },
            err_fn,
            None,
        ),
        other => return Err(format!("Unsupported output sample format: {other:?}")),
    }
    .map_err(|e| format!("Speaker stream build failed: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("Speaker stream play failed: {e}"))?;
    Ok(stream)
}

fn fill_output_f32(
    out: &mut [f32],
    dst_rate: u32,
    dst_channels: usize,
    control: &AudioControl,
    mixer: &Arc<Mutex<PlaybackMixer>>,
    mix_buf: &mut Vec<f32>,
    resampled: &mut Vec<f32>,
) {
    if control.deafened.load(Ordering::Relaxed) || dst_channels == 0 {
        out.fill(0.0);
        return;
    }
    let out_frames = out.len() / dst_channels;
    if out_frames == 0 {
        return;
    }
    let src_frames = if dst_rate == DISCORD_SAMPLE_RATE {
        out_frames
    } else {
        ((out_frames as u64 * DISCORD_SAMPLE_RATE as u64) / dst_rate.max(1) as u64).max(1) as usize
    };
    let vol = control.output_volume();
    if let Ok(mut m) = mixer.lock() {
        m.mix_stereo_48k(src_frames, vol, mix_buf);
    } else {
        out.fill(0.0);
        return;
    }
    let stereo_out: &[f32] = if dst_rate == DISCORD_SAMPLE_RATE {
        mix_buf.as_slice()
    } else {
        resampled.clear();
        resample_stereo_to_exact_frames(mix_buf, out_frames, resampled);
        resampled.as_slice()
    };

    for i in 0..out_frames {
        let l = stereo_out.get(i * 2).copied().unwrap_or(0.0);
        let r = stereo_out.get(i * 2 + 1).copied().unwrap_or(l);
        let base = i * dst_channels;
        if dst_channels == 1 {
            out[base] = (l + r) * 0.5;
        } else {
            out[base] = l;
            out[base + 1] = r;
            for ch in 2..dst_channels {
                out[base + ch] = 0.0;
            }
        }
    }
}

pub fn to_stereo_f32(data: &[f32], channels: usize, gain: f32) -> Vec<f32> {
    if channels <= 1 {
        let mut out = Vec::with_capacity(data.len() * 2);
        for &s in data {
            let v = (s * gain).clamp(-1.0, 1.0);
            out.push(v);
            out.push(v);
        }
        out
    } else {
        let frames = data.len() / channels;
        let mut out = Vec::with_capacity(frames * 2);
        for f in 0..frames {
            let l = (data[f * channels] * gain).clamp(-1.0, 1.0);
            let r = (data[f * channels + 1] * gain).clamp(-1.0, 1.0);
            out.push(l);
            out.push(r);
        }
        out
    }
}

pub fn resample_stereo_linear(src: &[f32], src_rate: u32, dst_rate: u32, out: &mut Vec<f32>) {
    let src_frames = src.len() / 2;
    if src_frames == 0 || src_rate == 0 || dst_rate == 0 {
        return;
    }
    let dst_frames = ((src_frames as f64) * (dst_rate as f64) / (src_rate as f64)).round() as usize;
    resample_stereo_to_exact_frames(src, dst_frames.max(1), out);
}

pub fn resample_stereo_to_exact_frames(src: &[f32], dst_frames: usize, out: &mut Vec<f32>) {
    let src_frames = src.len() / 2;
    if src_frames == 0 || dst_frames == 0 {
        return;
    }
    if src_frames == dst_frames {
        out.extend_from_slice(src);
        return;
    }
    out.reserve(dst_frames * 2);
    let ratio = (src_frames - 1) as f64 / (dst_frames.saturating_sub(1).max(1)) as f64;
    for i in 0..dst_frames {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(src_frames - 1);
        let next = (idx + 1).min(src_frames - 1);
        let frac = (pos - idx as f64) as f32;
        let l = src[idx * 2] * (1.0 - frac) + src[next * 2] * frac;
        let r = src[idx * 2 + 1] * (1.0 - frac) + src[next * 2 + 1] * frac;
        out.push(l);
        out.push(r);
    }
}

pub fn frame_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_sums_speakers_and_soft_clips() {
        let mut mixer = PlaybackMixer::default();
        mixer.push(1, &[0.6, -0.6, 0.8, 0.8]);
        mixer.push(2, &[0.6, 0.2, 0.8, 0.8]);
        let mut out = Vec::new();
        mixer.mix_stereo_48k(2, 1.0, &mut out);
        assert_eq!(out.len(), 4);
        assert!(out[0] > 0.7 && out[0] <= 1.0); // soft-clipped 1.2
        assert!((out[1] - (-0.4)).abs() < 1e-5);
        assert!(out[2] > 0.8 && out[2] <= 1.0);
    }

    #[test]
    fn mixer_applies_per_user_gain_before_global_volume_and_clipping() {
        let mut mixer = PlaybackMixer::default();
        mixer.set_ssrc_user(1, 10);
        mixer.set_ssrc_user(2, 20);
        mixer.set_ssrc_user(3, 30);
        mixer.set_user_volume(10, 3.0);
        mixer.set_user_volume(20, -1.0);
        mixer.push(1, &[0.6, 0.2]);
        mixer.push(2, &[0.8, 0.8]);
        mixer.push(3, &[0.2, 0.2]); // Mapped user with default gain.
        mixer.push(4, &[0.2, 0.2]); // Unmapped SSRC with default gain.
        let mut out = Vec::new();
        mixer.mix_stereo_48k(1, 0.75, &mut out);
        assert!((out[0] - 1.2_f32.tanh()).abs() < 1e-5);
        assert!((out[1] - 0.6).abs() < 1e-5);
        assert_eq!(mixer.user_volumes[&10], 2.0);
        assert_eq!(mixer.user_volumes[&20], 0.0);
    }

    #[test]
    fn mixer_local_mute_consumes_samples_and_can_be_cleared() {
        let mut mixer = PlaybackMixer::default();
        mixer.set_ssrc_user(1, 10);
        mixer.set_ssrc_user(2, 10);
        mixer.set_user_volume(10, 0.5);
        mixer.set_user_muted(10, true);
        mixer.push(1, &[0.8, 0.8, 0.4, 0.4]);
        mixer.push(2, &[0.8, 0.8]);
        mixer.push(3, &[0.1, 0.1]);
        let mut out = Vec::new();
        mixer.mix_stereo_48k(1, 1.0, &mut out);
        assert_eq!(out, vec![0.1, 0.1]);
        mixer.set_user_muted(10, false);
        mixer.mix_stereo_48k(1, 1.0, &mut out);
        assert_eq!(out, vec![0.2, 0.2]);
        mixer.remove(1);
        assert!(!mixer.ssrc_to_user.contains_key(&1));
        mixer.push(1, &[0.4, 0.4]);
        mixer.mix_stereo_48k(1, 1.0, &mut out);
        assert_eq!(out, vec![0.4, 0.4]);
    }

    #[test]
    fn mixer_load_user_prefs_replaces_and_clamps_preferences() {
        let mut mixer = PlaybackMixer::default();
        mixer.set_user_volume(99, 0.5);
        mixer.set_user_muted(99, true);
        mixer.load_user_prefs(
            &HashMap::from([
                ("10".into(), 3.0),
                ("20".into(), -1.0),
                ("30".into(), 0.5),
                ("invalid".into(), 1.0),
            ]),
            &HashSet::from(["10".into(), "invalid".into()]),
        );
        assert_eq!(
            mixer.user_volumes,
            HashMap::from([(10, 2.0), (20, 0.0), (30, 0.5)])
        );
        assert_eq!(mixer.user_muted, HashSet::from([10]));
        mixer.set_ssrc_user(1, 10);
        mixer.set_ssrc_user(2, 30);
        mixer.push(1, &[0.8, 0.8]);
        mixer.push(2, &[0.4, 0.4]);
        let mut out = Vec::new();
        mixer.mix_stereo_48k(1, 1.0, &mut out);
        assert_eq!(out, vec![0.2, 0.2]);
    }

    #[test]
    fn stereo_conversion_and_resampling() {
        let mono = vec![0.5f32; 441];
        let stereo = to_stereo_f32(&mono, 1, 1.0);
        assert_eq!(stereo.len(), 882);
        let mut resampled = Vec::new();
        resample_stereo_linear(&stereo, 44_100, 48_000, &mut resampled);
        assert_eq!(resampled.len(), 960);
        assert!((resampled[10] - 0.5).abs() < 1e-4);
        assert!((frame_rms(&resampled) - 0.5).abs() < 1e-4);
    }
}
