//! Windows screen/window enumeration, hardware encoder probing, viewer-optimized
//! quality/FPS/bitrate profiles, and low-latency FFmpeg capture/encode/decode pipelines.

use crate::model::{
    CaptureSource, ScreenFps, ScreenPreset, ScreenQuality, ScreenShareConfig, VideoEncoderPref,
};
use std::process::{Child, Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Concrete H.264 encoder backend selected for this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedEncoder {
    Nvenc,
    Amf,
    Qsv,
    MediaFoundation,
    Libx264,
}

impl ResolvedEncoder {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
            Self::MediaFoundation => "h264_mf",
            Self::Libx264 => "libx264",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Nvenc => "NVENC (GPU)",
            Self::Amf => "AMD AMF (GPU)",
            Self::Qsv => "Intel QSV (GPU)",
            Self::MediaFoundation => "Win MF (HW)",
            Self::Libx264 => "x264 (CPU)",
        }
    }

    #[allow(dead_code)]
    pub fn is_hardware(self) -> bool {
        !matches!(self, Self::Libx264)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackend {
    /// DXGI Desktop Duplication (GPU zero-copy, best for primary/GPU-attached monitors).
    Ddagrab,
    /// Windows GDI grab (works for windows, USB HDMI displays, and as DXGI fallback).
    Gdigrab,
    /// Synthetic lavfi test pattern (used for automated performance & quality benchmarks).
    #[allow(dead_code)]
    SyntheticTest,
}

impl CaptureBackend {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Ddagrab => "DXGI DD",
            Self::Gdigrab => "GDI",
            Self::SyntheticTest => "TestSrc",
        }
    }
}

/// Computed encoding parameters tuned for Discord Go Live viewer quality and low latency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodingProfile {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub target_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub bufsize_kbps: u32,
    pub gop_size: u32,
    pub scale_flags: &'static str,
    pub encoder: ResolvedEncoder,
}

impl EncodingProfile {
    /// Compute viewer-optimized encoding parameters from user quality/FPS/preset/source.
    pub fn compute(config: &ScreenShareConfig, encoder: ResolvedEncoder) -> Self {
        let (src_w, src_h) = config.source.dimensions();
        let (width, height) = config.quality.resolve_dimensions(src_w, src_h);
        let fps = config.fps.as_u32();

        // Base bitrates (kbps) calibrated for crisp H.264 viewing on Discord:
        // higher motion (60fps) needs ~1.6-1.8x the bitrate of 30fps to prevent macroblocking.
        let base_kbps: u32 = match (config.quality, config.fps) {
            (ScreenQuality::P480, ScreenFps::Fps15) => 900,
            (ScreenQuality::P480, ScreenFps::Fps30) => 1_500,
            (ScreenQuality::P480, ScreenFps::Fps60) => 2_500,

            (ScreenQuality::P720, ScreenFps::Fps15) => 1_500,
            (ScreenQuality::P720, ScreenFps::Fps30) => 2_500,
            (ScreenQuality::P720, ScreenFps::Fps60) => 4_500,

            (ScreenQuality::P1080, ScreenFps::Fps15) => 2_500,
            (ScreenQuality::P1080, ScreenFps::Fps30) => 4_500,
            (ScreenQuality::P1080, ScreenFps::Fps60) => 8_000,

            (ScreenQuality::P1440, ScreenFps::Fps15) => 4_000,
            (ScreenQuality::P1440, ScreenFps::Fps30) => 7_500,
            (ScreenQuality::P1440, ScreenFps::Fps60) => 12_000,

            (ScreenQuality::Source, _) => {
                // Scale dynamically with pixel rate (pixels * fps), clamped to 1.5..16 Mbps.
                let px = (width as u64) * (height as u64);
                let ref_px = 1920u64 * 1080u64;
                let fps_scale = match config.fps {
                    ScreenFps::Fps15 => 2_500u64,
                    ScreenFps::Fps30 => 4_500u64,
                    ScreenFps::Fps60 => 8_000u64,
                };
                let est = ((px * fps_scale) / ref_px) as u32;
                est.clamp(1_500, 16_000)
            }
        };

        let (target_bitrate_kbps, max_bitrate_kbps, scale_flags) = match config.preset {
            ScreenPreset::SmoothVideo => (base_kbps, base_kbps, "bilinear"),
            ScreenPreset::ReadableText => {
                let boosted = ((base_kbps as f32) * 1.25).round() as u32;
                (boosted.min(18_000), (boosted + 1000).min(18_000), "lanczos")
            }
            ScreenPreset::LowBandwidth => {
                let reduced = ((base_kbps as f32) * 0.65).round() as u32;
                (reduced.max(600), reduced.max(600), "bilinear")
            }
        };

        // Tight VBV buffer (~0.5s) prevents bursty IDR spikes that cause viewer stutter/packet loss.
        let bufsize_kbps = (max_bitrate_kbps / 2).max(500);
        // Keyframe every 2 seconds: fast join time for new viewers + quick recovery from packet loss.
        let gop_size = (fps * 2).max(15);

        Self {
            width,
            height,
            fps,
            target_bitrate_kbps,
            max_bitrate_kbps,
            bufsize_kbps,
            gop_size,
            scale_flags,
            encoder,
        }
    }
}

/// Check if `ffmpeg` is available and probe supported H.264 encoders on this machine.
pub fn probe_system_encoders() -> (bool, Vec<String>) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-encoders"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let Ok(out) = cmd.output() else {
        return (false, Vec::new());
    };
    if !out.status.success() {
        return (false, Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let candidates = ["h264_nvenc", "h264_amf", "h264_qsv", "h264_mf", "libx264"];
    let mut found = Vec::new();
    for c in candidates {
        if text.contains(c) {
            // Verify hardware encoders actually initialize on the current GPU.
            if c == "libx264" || verify_encoder_works(c) {
                found.push(c.to_string());
            }
        }
    }
    (true, found)
}

/// Quick 1-frame synthetic smoke test to verify a hardware encoder initializes on this GPU.
fn verify_encoder_works(encoder: &str) -> bool {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:r=30:d=0.05",
        "-frames:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.status().is_ok_and(|s| s.success())
}

/// Resolve the user's encoder preference against actually working system encoders.
pub fn select_encoder(pref: VideoEncoderPref, detected: &[String]) -> ResolvedEncoder {
    let has = |name: &str| detected.iter().any(|d| d == name);
    match pref {
        VideoEncoderPref::Nvenc if has("h264_nvenc") => ResolvedEncoder::Nvenc,
        VideoEncoderPref::MediaFoundation if has("h264_mf") => ResolvedEncoder::MediaFoundation,
        VideoEncoderPref::SoftwareX264 => ResolvedEncoder::Libx264,
        _ => {
            if has("h264_nvenc") {
                ResolvedEncoder::Nvenc
            } else if has("h264_amf") {
                ResolvedEncoder::Amf
            } else if has("h264_qsv") {
                ResolvedEncoder::Qsv
            } else if has("h264_mf") {
                ResolvedEncoder::MediaFoundation
            } else {
                ResolvedEncoder::Libx264
            }
        }
    }
}

/// Build FFmpeg CLI arguments for low-latency Annex-B H.264 output to `pipe:1`.
pub fn build_ffmpeg_encode_args(
    source: &CaptureSource,
    profile: &EncodingProfile,
    backend: CaptureBackend,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-fflags".into(),
        "nobuffer".into(),
    ];

    let fps_str = profile.fps.to_string();
    let mut vf_parts: Vec<String> = Vec::new();

    match backend {
        CaptureBackend::Ddagrab => {
            let output_idx = match source {
                CaptureSource::Monitor { index, .. } => *index,
                CaptureSource::Window { .. } => 0,
            };
            args.extend([
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                format!("ddagrab=output_idx={output_idx}:framerate={fps_str}:draw_mouse=1"),
            ]);
            vf_parts.push("hwdownload".into());
            vf_parts.push("format=bgra".into());
        }
        CaptureBackend::Gdigrab => {
            args.extend([
                "-f".into(),
                "gdigrab".into(),
                "-framerate".into(),
                fps_str.clone(),
                "-draw_mouse".into(),
                "1".into(),
            ]);
            match source {
                CaptureSource::Monitor {
                    x,
                    y,
                    width,
                    height,
                    ..
                } => {
                    args.extend([
                        "-offset_x".into(),
                        x.to_string(),
                        "-offset_y".into(),
                        y.to_string(),
                        "-video_size".into(),
                        format!("{width}x{height}"),
                        "-i".into(),
                        "desktop".into(),
                    ]);
                }
                CaptureSource::Window { title, .. } => {
                    args.extend(["-i".into(), format!("title={title}")]);
                }
            }
        }
        CaptureBackend::SyntheticTest => {
            args.extend([
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                format!("testsrc2=size={}x{}:rate={fps_str}", profile.width, profile.height),
            ]);
        }
    }

    // Scale to target dimensions (always even) only when source dimensions differ; always emit universal yuv420p.
    let (src_w, src_h) = match backend {
        CaptureBackend::SyntheticTest => (profile.width, profile.height),
        _ => source.dimensions(),
    };
    if src_w != profile.width || src_h != profile.height {
        vf_parts.push(format!(
            "scale={}:{}:flags={}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2",
            profile.width, profile.height, profile.scale_flags, profile.width, profile.height
        ));
    }
    vf_parts.push("format=yuv420p".into());
    args.extend(["-vf".into(), vf_parts.join(",")]);

    let bitrate = format!("{}k", profile.target_bitrate_kbps);
    let maxrate = format!("{}k", profile.max_bitrate_kbps);
    let bufsize = format!("{}k", profile.bufsize_kbps);
    let gop = profile.gop_size.to_string();

    args.extend(["-c:v".into(), profile.encoder.ffmpeg_name().into()]);

    match profile.encoder {
        ResolvedEncoder::Nvenc => {
            args.extend([
                "-preset".into(),
                "p3".into(),
                "-tune".into(),
                "ull".into(),
                "-zerolatency".into(),
                "1".into(),
                "-rc".into(),
                "cbr".into(),
                "-profile:v".into(),
                "main".into(),
                "-bf".into(),
                "0".into(),
                "-aud".into(),
                "1".into(),
                "-forced-idr".into(),
                "1".into(),
                "-g".into(),
                gop,
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
            ]);
        }
        ResolvedEncoder::Amf => {
            args.extend([
                "-usage".into(),
                "ultralowlatency".into(),
                "-rc".into(),
                "cbr".into(),
                "-profile:v".into(),
                "main".into(),
                "-bf".into(),
                "0".into(),
                "-aud".into(),
                "1".into(),
                "-header_insertion_mode".into(),
                "idr".into(),
                "-g".into(),
                gop,
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
            ]);
        }
        ResolvedEncoder::Qsv => {
            args.extend([
                "-preset".into(),
                "veryfast".into(),
                "-profile:v".into(),
                "main".into(),
                "-bf".into(),
                "0".into(),
                "-aud".into(),
                "1".into(),
                "-g".into(),
                gop,
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
            ]);
        }
        ResolvedEncoder::MediaFoundation => {
            args.extend([
                "-rate_control".into(),
                "cbr".into(),
                "-scenario".into(),
                "live_streaming".into(),
                "-bf".into(),
                "0".into(),
                "-g".into(),
                gop,
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
            ]);
        }
        ResolvedEncoder::Libx264 => {
            args.extend([
                "-preset".into(),
                "veryfast".into(),
                "-tune".into(),
                "zerolatency".into(),
                "-profile:v".into(),
                "main".into(),
                "-bf".into(),
                "0".into(),
                "-x264-params".into(),
                format!(
                    "aud=1:repeat-headers=1:annexb=1:keyint={}:min-keyint={}:scenecut=0:nal-hrd=cbr",
                    profile.gop_size, profile.gop_size
                ),
                "-g".into(),
                gop,
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
            ]);
        }
    }

    // Ensure SPS/PPS are emitted before every keyframe for mid-stream joiners.
    args.extend([
        "-bsf:v".into(),
        "dump_extra=freq=keyframe".into(),
        "-an".into(),
        "-f".into(),
        "h264".into(),
        "pipe:1".into(),
    ]);
    args
}

/// Spawn the FFmpeg capture+encode child process.
pub fn spawn_capture_encoder(
    source: &CaptureSource,
    profile: &EncodingProfile,
    backend: CaptureBackend,
) -> Result<Child, String> {
    let args = build_ffmpeg_encode_args(source, profile, backend);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn()
        .map_err(|e| format!("Failed to start ffmpeg ({}): {e}", profile.encoder.ffmpeg_name()))
}

/// Spawn an FFmpeg H.264 -> raw RGBA decoder process for watching incoming streams.
pub fn spawn_h264_decoder(out_w: u32, out_h: u32) -> Result<Child, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-f",
        "h264",
        "-i",
        "pipe:0",
        "-vf",
        &format!("scale={out_w}:{out_h}:flags=bilinear,format=rgba"),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn()
        .map_err(|e| format!("Failed to start ffmpeg H.264 decoder: {e}"))
}

/// Enumerate all connected monitors and visible application windows on Windows.
pub fn enumerate_sources() -> Vec<CaptureSource> {
    #[cfg(windows)]
    {
        let mut sources = enumerate_monitors_win32();
        sources.extend(enumerate_windows_win32());
        sources
    }
    #[cfg(not(windows))]
    {
        vec![CaptureSource::Monitor {
            index: 0,
            name: "Primary Display".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            primary: true,
        }]
    }
}

#[cfg(windows)]
fn enumerate_monitors_win32() -> Vec<CaptureSource> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW,
        ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFOEXW,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    struct MonitorRaw {
        name: String,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        refresh_hz: u32,
        primary: bool,
    }

    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        let list = &mut *(data as *mut Vec<MonitorRaw>);
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo) != 0 {
            let r = info.monitorInfo.rcMonitor;
            let w = (r.right - r.left).max(0) as u32;
            let h = (r.bottom - r.top).max(0) as u32;
            let nul = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let raw_name = String::from_utf16_lossy(&info.szDevice[..nul]);
            let clean_name = raw_name
                .trim_start_matches(r"\\.\")
                .to_string();

            let mut devmode: DEVMODEW = std::mem::zeroed();
            devmode.dmSize = size_of::<DEVMODEW>() as u16;
            let mut refresh_hz = 60u32;
            let mut actual_w = w;
            let mut actual_h = h;
            if EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut devmode)
                != 0
            {
                if devmode.dmDisplayFrequency > 0 {
                    refresh_hz = devmode.dmDisplayFrequency;
                }
                if devmode.dmPelsWidth > 0 && devmode.dmPelsHeight > 0 {
                    actual_w = devmode.dmPelsWidth;
                    actual_h = devmode.dmPelsHeight;
                }
            }

            if actual_w >= 64 && actual_h >= 64 {
                list.push(MonitorRaw {
                    name: clean_name,
                    x: r.left,
                    y: r.top,
                    width: actual_w,
                    height: actual_h,
                    refresh_hz,
                    primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                });
            }
        }
        1
    }

    let mut raw: Vec<MonitorRaw> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(callback),
            &mut raw as *mut Vec<MonitorRaw> as LPARAM,
        );
    }

    // Put primary monitor first, then sort left-to-right.
    raw.sort_by(|a, b| b.primary.cmp(&a.primary).then(a.x.cmp(&b.x)));

    raw.into_iter()
        .enumerate()
        .map(|(index, m)| CaptureSource::Monitor {
            index,
            name: m.name,
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            refresh_hz: m.refresh_hz,
            primary: m.primary,
        })
        .collect()
}

#[cfg(windows)]
fn enumerate_windows_win32() -> Vec<CaptureSource> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsIconic,
        IsWindowVisible,
    };

    unsafe extern "system" fn callback(hwnd: HWND, data: LPARAM) -> i32 {
        let list = &mut *(data as *mut Vec<CaptureSource>);
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return 1;
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut u32 as *mut std::ffi::c_void,
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return 1;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return 1;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let written = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if written <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&buf[..written as usize])
            .trim()
            .to_string();
        if title.is_empty()
            || title == "Program Manager"
            || title == "Windows Input Experience"
            || title == "Microsoft Text Input Application"
        {
            return 1;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let w = (rect.right - rect.left).max(0) as u32;
        let h = (rect.bottom - rect.top).max(0) as u32;
        if w < 160 || h < 120 {
            return 1;
        }
        list.push(CaptureSource::Window {
            hwnd: hwnd as isize,
            title,
            width: w,
            height: h,
        });
        1
    }

    let mut windows: Vec<CaptureSource> = Vec::new();
    unsafe {
        EnumWindows(
            Some(callback),
            &mut windows as *mut Vec<CaptureSource> as LPARAM,
        );
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor_1440p() -> CaptureSource {
        CaptureSource::Monitor {
            index: 0,
            name: "DISPLAY1".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 143,
            primary: true,
        }
    }

    #[test]
    fn quality_dimensions_preserve_aspect_and_even_alignment() {
        assert_eq!(ScreenQuality::P480.resolve_dimensions(2560, 1440), (854, 480));
        assert_eq!(ScreenQuality::P720.resolve_dimensions(2560, 1440), (1280, 720));
        assert_eq!(ScreenQuality::P1080.resolve_dimensions(2560, 1440), (1920, 1080));
        assert_eq!(ScreenQuality::P1440.resolve_dimensions(2560, 1440), (2560, 1440));
        assert_eq!(ScreenQuality::Source.resolve_dimensions(2560, 1080), (2560, 1080));
        // Never upscales a 720p window to 1080p
        assert_eq!(ScreenQuality::P1080.resolve_dimensions(1280, 720), (1280, 720));
        // Odd source dimensions are clamped to even for YUV420P
        let (w, h) = ScreenQuality::Source.resolve_dimensions(1365, 767);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
    }

    #[test]
    fn encoding_profiles_scale_with_fps_quality_and_preset() {
        let base_cfg = ScreenShareConfig {
            source: monitor_1440p(),
            quality: ScreenQuality::P1080,
            fps: ScreenFps::Fps30,
            preset: ScreenPreset::SmoothVideo,
            encoder_pref: VideoEncoderPref::Auto,
            share_audio: false,
        };
        let p30 = EncodingProfile::compute(&base_cfg, ResolvedEncoder::Nvenc);
        let mut cfg60 = base_cfg.clone();
        cfg60.fps = ScreenFps::Fps60;
        let p60 = EncodingProfile::compute(&cfg60, ResolvedEncoder::Nvenc);
        assert!(p60.target_bitrate_kbps > p30.target_bitrate_kbps);
        assert_eq!(p30.gop_size, 60);
        assert_eq!(p60.gop_size, 120);

        let mut cfg_text = cfg60.clone();
        cfg_text.preset = ScreenPreset::ReadableText;
        let p_text = EncodingProfile::compute(&cfg_text, ResolvedEncoder::Nvenc);
        assert_eq!(p_text.scale_flags, "lanczos");
        assert!(p_text.target_bitrate_kbps > p60.target_bitrate_kbps);

        let mut cfg_low = cfg60.clone();
        cfg_low.preset = ScreenPreset::LowBandwidth;
        let p_low = EncodingProfile::compute(&cfg_low, ResolvedEncoder::Nvenc);
        assert!(p_low.target_bitrate_kbps < p60.target_bitrate_kbps);
    }

    #[test]
    fn encoder_selection_prefers_hardware_and_respects_override() {
        let det = vec!["h264_nvenc".into(), "h264_mf".into(), "libx264".into()];
        assert_eq!(select_encoder(VideoEncoderPref::Auto, &det), ResolvedEncoder::Nvenc);
        assert_eq!(
            select_encoder(VideoEncoderPref::MediaFoundation, &det),
            ResolvedEncoder::MediaFoundation
        );
        assert_eq!(
            select_encoder(VideoEncoderPref::SoftwareX264, &det),
            ResolvedEncoder::Libx264
        );
        assert_eq!(select_encoder(VideoEncoderPref::Auto, &["libx264".into()]), ResolvedEncoder::Libx264);
    }

    #[test]
    fn ffmpeg_args_contain_zero_latency_and_repeat_headers() {
        let cfg = ScreenShareConfig {
            source: monitor_1440p(),
            quality: ScreenQuality::P1080,
            fps: ScreenFps::Fps60,
            preset: ScreenPreset::SmoothVideo,
            encoder_pref: VideoEncoderPref::Nvenc,
            share_audio: false,
        };
        let profile = EncodingProfile::compute(&cfg, ResolvedEncoder::Nvenc);
        let args = build_ffmpeg_encode_args(&cfg.source, &profile, CaptureBackend::Ddagrab);
        assert!(args.contains(&"h264_nvenc".to_string()));
        assert!(args.contains(&"ull".to_string()));
        assert!(args.contains(&"0".to_string())); // -bf 0
        assert!(args.contains(&"dump_extra=freq=keyframe".to_string()));
    }

    #[test]
    fn win32_enumeration_finds_monitors() {
        let sources = enumerate_sources();
        assert!(
            sources
                .iter()
                .any(|s| matches!(s, CaptureSource::Monitor { .. })),
            "expected at least one display monitor"
        );
    }
}
