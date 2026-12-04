use super::{AudioMode, SpeedPreset, VideoCodec, VideoConfig, VideoContainer};
use crate::media::ImageEntry;
use image::RgbaImage;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct EncoderOption {
    pub name: String,
    pub label: String,
    pub codec: VideoCodec,
    pub hardware: bool,
}

#[derive(Clone, Debug, Default)]
pub struct VideoCapabilities {
    pub ffmpeg_available: bool,
    pub encoders: Vec<EncoderOption>,
    pub has_vaapi_device: bool,
}

impl VideoCapabilities {
    pub fn encoders_for(&self, codec: VideoCodec) -> Vec<&EncoderOption> {
        self.encoders.iter().filter(|e| e.codec == codec).collect()
    }

    pub fn software_encoder(&self, codec: VideoCodec) -> Option<&EncoderOption> {
        self.encoders
            .iter()
            .find(|e| e.codec == codec && !e.hardware)
    }

    pub fn hardware_encoder(&self, codec: VideoCodec) -> Option<&EncoderOption> {
        self.encoders
            .iter()
            .find(|e| e.codec == codec && e.hardware)
    }

    pub fn resolve_encoder(&self, config: &VideoConfig) -> Result<EncoderOption, String> {
        if !config.encoder.is_empty()
            && let Some(found) = self
                .encoders
                .iter()
                .find(|e| e.name == config.encoder && e.codec == config.codec)
        {
            return Ok(found.clone());
        }
        if config.use_hardware
            && let Some(hw) = self.hardware_encoder(config.codec)
        {
            return Ok(hw.clone());
        }
        if let Some(sw) = self.software_encoder(config.codec) {
            return Ok(sw.clone());
        }
        if let Some(any) = self.encoders_for(config.codec).into_iter().next() {
            return Ok(any.clone());
        }
        Err(format!(
            "No working FFmpeg encoder found for {}",
            config.codec.label()
        ))
    }
}

static CAPABILITIES: OnceLock<VideoCapabilities> = OnceLock::new();

/// Probes `ffmpeg -encoders` and verifies hardware encoders with a real 1-frame
/// test encode (cached once per process) so unavailable GPU encoders are never offered.
pub fn capabilities() -> &'static VideoCapabilities {
    CAPABILITIES.get_or_init(probe_capabilities)
}

/// Returns already-probed capabilities without blocking the caller.
pub fn capabilities_cached() -> Option<&'static VideoCapabilities> {
    CAPABILITIES.get()
}

fn probe_capabilities() -> VideoCapabilities {
    let output = match crate::runtime::tool("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return VideoCapabilities::default(),
    };
    let listed = parse_ffmpeg_encoders(&String::from_utf8_lossy(&output.stdout));
    let vaapi_device = Path::new("/dev/dri/renderD128").exists();

    let mut caps = VideoCapabilities {
        ffmpeg_available: true,
        encoders: Vec::new(),
        has_vaapi_device: vaapi_device,
    };

    let software_candidates: &[(&str, &str, VideoCodec)] = &[
        ("libx265", "Software · libx265", VideoCodec::H265),
        ("libx264", "Software · libx264", VideoCodec::H264),
        ("libsvtav1", "Software · SVT-AV1", VideoCodec::Av1),
        ("libaom-av1", "Software · libaom-av1", VideoCodec::Av1),
        ("libvpx-vp9", "Software · libvpx-vp9", VideoCodec::Vp9),
    ];
    for &(name, label, codec) in software_candidates {
        if listed.contains(name) {
            caps.encoders.push(EncoderOption {
                name: name.into(),
                label: label.into(),
                codec,
                hardware: false,
            });
        }
    }

    let hw_candidates: &[(&str, &str, VideoCodec)] = &[
        #[cfg(target_os = "macos")]
        (
            "hevc_videotoolbox",
            "Hardware · Apple VideoToolbox (HEVC)",
            VideoCodec::H265,
        ),
        #[cfg(target_os = "macos")]
        (
            "h264_videotoolbox",
            "Hardware · Apple VideoToolbox (H.264)",
            VideoCodec::H264,
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "hevc_nvenc",
            "Hardware · NVIDIA NVENC (HEVC)",
            VideoCodec::H265,
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "h264_nvenc",
            "Hardware · NVIDIA NVENC (H.264)",
            VideoCodec::H264,
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "av1_nvenc",
            "Hardware · NVIDIA NVENC (AV1)",
            VideoCodec::Av1,
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "hevc_qsv",
            "Hardware · Intel Quick Sync (HEVC)",
            VideoCodec::H265,
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "h264_qsv",
            "Hardware · Intel Quick Sync (H.264)",
            VideoCodec::H264,
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "av1_qsv",
            "Hardware · Intel Quick Sync (AV1)",
            VideoCodec::Av1,
        ),
        #[cfg(target_os = "windows")]
        ("hevc_amf", "Hardware · AMD AMF (HEVC)", VideoCodec::H265),
        #[cfg(target_os = "windows")]
        ("h264_amf", "Hardware · AMD AMF (H.264)", VideoCodec::H264),
        #[cfg(target_os = "windows")]
        ("av1_amf", "Hardware · AMD AMF (AV1)", VideoCodec::Av1),
        #[cfg(target_os = "linux")]
        ("hevc_vaapi", "Hardware · VA-API (HEVC)", VideoCodec::H265),
        #[cfg(target_os = "linux")]
        ("h264_vaapi", "Hardware · VA-API (H.264)", VideoCodec::H264),
        #[cfg(target_os = "linux")]
        ("av1_vaapi", "Hardware · VA-API (AV1)", VideoCodec::Av1),
    ];

    let to_probe: Vec<&(&str, &str, VideoCodec)> = hw_candidates
        .iter()
        .filter(|&&(name, _, _)| {
            listed.contains(name) && (!name.ends_with("_vaapi") || vaapi_device)
        })
        .collect();
    let mut probed = vec![false; to_probe.len()];
    std::thread::scope(|scope| {
        for (slot, &&(name, _, _)) in probed.iter_mut().zip(to_probe.iter()) {
            scope.spawn(move || {
                *slot = test_hw_encoder(name, vaapi_device);
            });
        }
    });
    for (&(name, label, codec), ok) in to_probe.into_iter().zip(probed) {
        if ok {
            caps.encoders.push(EncoderOption {
                name: name.into(),
                label: label.into(),
                codec,
                hardware: true,
            });
        }
    }

    caps
}

fn parse_ffmpeg_encoders(stdout: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if trimmed.len() > 7 && trimmed.starts_with('V') {
            let mut parts = trimmed.split_whitespace();
            let _flags = parts.next();
            if let Some(name) = parts.next() {
                set.insert(name.to_string());
            }
        }
    }
    set
}

fn test_hw_encoder(name: &str, vaapi_device: bool) -> bool {
    let mut cmd = crate::runtime::tool("ffmpeg");
    cmd.args(["-hide_banner", "-v", "error", "-nostdin"]);
    if name.ends_with("_vaapi") && vaapi_device {
        cmd.args(["-vaapi_device", "/dev/dri/renderD128"]);
    }
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:d=0.04",
        "-frames:v",
        "1",
    ]);
    if name.ends_with("_vaapi") {
        cmd.args(["-vf", "format=nv12,hwupload"]);
    }
    cmd.args(["-c:v", name, "-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Extracts duration in seconds from catalog metadata, falling back to `ffmpeg -i`.
pub fn probe_duration_secs(entry: &ImageEntry) -> Option<f64> {
    if let Some(dur) = entry.metadata.get("Duration").and_then(|v| v.as_f64())
        && dur.is_finite()
        && dur > 0.0
    {
        return Some(dur);
    }
    if let Some(text) = entry.metadata.get("Duration").and_then(|v| v.as_str())
        && let Some(dur) = parse_hms_duration(text)
    {
        return Some(dur);
    }
    probe_duration_via_ffmpeg(&entry.path)
}

pub fn probe_duration_via_ffmpeg(path: &Path) -> Option<f64> {
    let out = crate::runtime::tool("ffmpeg")
        .args(["-hide_banner", "-i"])
        .arg(path)
        .output()
        .ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in stderr.lines() {
        if let Some(pos) = line.find("Duration:") {
            let rest = line[pos + "Duration:".len()..].trim();
            let token = rest.split(',').next().unwrap_or("").trim();
            if let Some(secs) = parse_hms_duration(token) {
                return Some(secs);
            }
        }
    }
    None
}

fn parse_hms_duration(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if let Ok(secs) = trimmed.parse::<f64>()
        && secs.is_finite()
        && secs > 0.0
    {
        return Some(secs);
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() == 3 {
        let h: f64 = parts[0].trim().parse().ok()?;
        let m: f64 = parts[1].trim().parse().ok()?;
        let s: f64 = parts[2].trim().parse().ok()?;
        let total = h * 3600.0 + m * 60.0 + s;
        if total.is_finite() && total > 0.0 {
            return Some(total);
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct VideoEncodeProgress {
    pub out_time_secs: f64,
    pub speed: String,
}

#[derive(Clone, Debug)]
pub struct VideoEncodeResult {
    pub encoder_used: String,
    pub elapsed_ms: u64,
}

/// Encodes `input` into `output` using `config`. If `clip` is `Some((start_secs, duration_secs))`,
/// encodes only that sub-range for fast test-clip comparison.
pub fn encode_video(
    input: &Path,
    output: &Path,
    config: &VideoConfig,
    preserve_metadata: bool,
    clip: Option<(f64, f64)>,
    cancel: &AtomicBool,
    on_progress: impl FnMut(VideoEncodeProgress),
) -> Result<VideoEncodeResult, String> {
    encode_video_with_threads(
        input,
        output,
        config,
        preserve_metadata,
        clip,
        0,
        cancel,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn encode_video_with_threads(
    input: &Path,
    output: &Path,
    config: &VideoConfig,
    preserve_metadata: bool,
    clip: Option<(f64, f64)>,
    encode_threads: usize,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(VideoEncodeProgress),
) -> Result<VideoEncodeResult, String> {
    let caps = capabilities();
    if !caps.ffmpeg_available {
        return Err("FFmpeg was not found on PATH".into());
    }
    let encoder = caps.resolve_encoder(config)?;
    let container = if config.codec.compatible_with_container(config.container) {
        config.container
    } else {
        config.codec.default_container()
    };

    let started = Instant::now();
    let mut cmd = crate::runtime::tool("ffmpeg");
    cmd.args(["-hide_banner", "-y", "-nostdin", "-v", "error"]);

    let is_vaapi = encoder.name.ends_with("_vaapi");
    if is_vaapi && caps.has_vaapi_device {
        cmd.args(["-vaapi_device", "/dev/dri/renderD128"]);
    }

    if let Some((start, _)) = clip
        && start > 0.01
    {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    cmd.arg("-i").arg(input);
    if let Some((_, dur)) = clip {
        cmd.args(["-t", &format!("{dur:.3}")]);
    }

    // Explicit stream mapping: primary video + optional audio + optional subtitles,
    // dropping data/timecode tracks (iPhone mebx/tmcd tracks break MP4/MKV muxing).
    cmd.args(["-map", "0:v:0", "-dn"]);
    if config.audio_mode != AudioMode::Strip {
        cmd.args(["-map", "0:a?"]);
    }
    cmd.args(["-map", "0:s?"]);
    match container {
        VideoContainer::Mkv => {
            cmd.args(["-c:s", "copy"]);
        }
        VideoContainer::Mp4 | VideoContainer::Mov => {
            cmd.args(["-c:s", "mov_text"]);
        }
        VideoContainer::Webm => {
            cmd.args(["-c:s", "webvtt"]);
        }
    }
    // Preserve exact VFR cadence when uncapped; when capping FPS, omit `-fps_mode passthrough`
    // because FFmpeg 7+/9+ rejects `-fpsmax` combined with non-CFR `-fps_mode`.
    if let Some(fps) = config.fps_cap.value() {
        cmd.args(["-fpsmax", &fps.to_string()]);
    } else {
        cmd.args(["-fps_mode", "passthrough"]);
    }

    // Metadata & chapters
    if preserve_metadata {
        cmd.args(["-map_metadata", "0"]);
        if !matches!(container, VideoContainer::Webm) {
            cmd.args(["-map_chapters", "0"]);
        }
    } else {
        cmd.args(["-map_metadata", "-1", "-map_chapters", "-1"]);
    }

    // Video filter chain (short-edge scaling so portrait videos aren't over-shrunk, VAAPI upload)
    let mut vf_parts: Vec<String> = Vec::new();
    if let Some(cap) = config.resolution_cap.max_height() {
        vf_parts.push(format!(
            "scale='if(gt(min(iw,ih),{cap}),trunc(iw*{cap}/min(iw,ih)/2)*2,trunc(iw/2)*2)':'if(gt(min(iw,ih),{cap}),trunc(ih*{cap}/min(iw,ih)/2)*2,trunc(ih/2)*2)'"
        ));
    } else {
        vf_parts.push("scale=trunc(iw/2)*2:trunc(ih/2)*2".into());
    }
    if is_vaapi {
        // h264_vaapi does not support 10-bit p010 surfaces.
        if config.ten_bit && encoder.name != "h264_vaapi" {
            vf_parts.push("format=p010,hwupload".into());
        } else {
            vf_parts.push("format=nv12,hwupload".into());
        }
    }
    if !vf_parts.is_empty() {
        cmd.args(["-vf", &vf_parts.join(",")]);
    }

    // Video codec & encoder-specific pixel format and quality/speed settings
    cmd.args(["-c:v", &encoder.name]);
    if encode_threads > 0 && !encoder.hardware {
        let threads_str = encode_threads.to_string();
        cmd.args(["-threads", &threads_str]);
        match encoder.name.as_str() {
            "libx265" => {
                cmd.args(["-x265-params", &format!("pools={encode_threads}")]);
            }
            "libsvtav1" => {
                cmd.args(["-svtav1-params", &format!("lp={encode_threads}")]);
            }
            _ => {}
        }
    }
    if !is_vaapi {
        let supports_ten_bit = !encoder.name.ends_with("_amf")
            && !matches!(
                encoder.name.as_str(),
                "h264_videotoolbox" | "h264_nvenc" | "h264_qsv"
            );
        let pix_fmt = if config.ten_bit && supports_ten_bit {
            if matches!(
                encoder.name.as_str(),
                "hevc_videotoolbox" | "hevc_nvenc" | "av1_nvenc" | "hevc_qsv" | "av1_qsv"
            ) {
                "p010le"
            } else {
                "yuv420p10le"
            }
        } else {
            "yuv420p"
        };
        cmd.args(["-pix_fmt", pix_fmt]);
    }
    append_encoder_rate_args(&mut cmd, &encoder, config);

    if config.codec == VideoCodec::H265
        && matches!(container, VideoContainer::Mp4 | VideoContainer::Mov)
    {
        cmd.args(["-tag:v", "hvc1"]);
    }

    // Audio encoding
    append_audio_args(&mut cmd, config, container);

    // Container muxer options
    if matches!(container, VideoContainer::Mp4 | VideoContainer::Mov) {
        let movflags = if preserve_metadata {
            "+faststart+use_metadata_tags"
        } else {
            "+faststart"
        };
        cmd.args(["-movflags", movflags]);
    }

    cmd.args(["-progress", "pipe:1", "-nostats"]);
    cmd.args(["-f", container.ffmpeg_muxer()]);
    cmd.arg(output);

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not launch FFmpeg: {e}"))?;

    let stdout = child.stdout.take().ok_or("Missing FFmpeg stdout pipe")?;
    let mut stderr = child.stderr.take().ok_or("Missing FFmpeg stderr pipe")?;

    // Drain stderr concurrently so the pipe can never fill and deadlock.
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        buf
    });

    // Monitor cancellation asynchronously so a blocked `read_line` (e.g. during encoder
    // buffering or `+faststart` remuxing) still terminates FFmpeg promptly.
    let child_arc = Arc::new(Mutex::new(Some(child)));
    let cancel_done = Arc::new(AtomicBool::new(false));
    let killed_by_cancel = Arc::new(AtomicBool::new(false));
    let cancel_watcher = {
        let child_arc = child_arc.clone();
        let cancel_done = cancel_done.clone();
        let killed_by_cancel = killed_by_cancel.clone();
        // Safety: `cancel` lives for the duration of `encode_video`, and we join `cancel_watcher`
        // before returning. Copy its state via a raw pointer? Avoid unsafe by polling in a scoped
        // or dedicated thread? Even cleaner: use std::thread::scope below!
        (child_arc, cancel_done, killed_by_cancel)
    };
    let (child_watch, done_watch, killed_watch) = cancel_watcher;

    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done_watch.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    killed_watch.store(true, Ordering::Relaxed);
                    if let Some(ref mut c) = *child_watch.lock().unwrap() {
                        let _ = c.kill();
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });

        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut cur_time = 0.0f64;
        let mut cur_speed = String::new();

        loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if let Some(val) = trimmed.strip_prefix("out_time_us=") {
                        if let Ok(us) = val.parse::<i64>()
                            && us >= 0
                        {
                            cur_time = us as f64 / 1_000_000.0;
                        }
                    } else if let Some(val) = trimmed.strip_prefix("speed=") {
                        cur_speed = val.trim().to_string();
                    } else if trimmed == "progress=continue" || trimmed == "progress=end" {
                        on_progress(VideoEncodeProgress {
                            out_time_secs: cur_time,
                            speed: cur_speed.clone(),
                        });
                    }
                }
                Err(_) => break,
            }
        }

        done_watch.store(true, Ordering::Relaxed);
    });

    let mut child = child_arc.lock().unwrap().take().unwrap();
    if cancel.load(Ordering::Relaxed) || killed_by_cancel.load(Ordering::Relaxed) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_handle.join();
        return Err("Cancelled".into());
    }
    let status = child
        .wait()
        .map_err(|e| format!("FFmpeg wait failed: {e}"))?;
    let stderr_text = stderr_handle.join().unwrap_or_default();

    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if !status.success() {
        let msg = stderr_text.trim();
        let detail = if msg.is_empty() {
            format!("FFmpeg exited with status {status}")
        } else {
            msg.lines()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ")
        };
        if encoder.hardware {
            return Err(format!(
                "Hardware encoder {} failed (try switching to software): {detail}",
                encoder.name
            ));
        }
        return Err(format!("FFmpeg failed: {detail}"));
    }

    Ok(VideoEncodeResult {
        encoder_used: encoder.name,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn append_encoder_rate_args(
    cmd: &mut std::process::Command,
    encoder: &EncoderOption,
    config: &VideoConfig,
) {
    let q = config.quality.clamp(1, 100);
    let crf = config.mapped_crf();

    if let Some(kbps) = config.target_bitrate_kbps.filter(|&b| b >= 100) {
        cmd.args(["-b:v", &format!("{kbps}k")]);
        append_encoder_speed_preset(cmd, &encoder.name, config.speed);
        return;
    }

    match encoder.name.as_str() {
        "libx264" | "libx265" => {
            cmd.args(["-crf", &crf.to_string()]);
            append_software_preset(cmd, &encoder.name, config.speed);
        }
        "libsvtav1" => {
            cmd.args(["-crf", &crf.to_string()]);
            let preset = match config.speed {
                SpeedPreset::Fast => "8",
                SpeedPreset::Balanced => "6",
                SpeedPreset::Best => "4",
            };
            cmd.args(["-preset", preset]);
        }
        "libaom-av1" => {
            cmd.args(["-crf", &crf.to_string(), "-b:v", "0"]);
            let cpu_used = match config.speed {
                SpeedPreset::Fast => "6",
                SpeedPreset::Balanced => "4",
                SpeedPreset::Best => "2",
            };
            cmd.args(["-cpu-used", cpu_used]);
        }
        "libvpx-vp9" => {
            cmd.args(["-crf", &crf.to_string(), "-b:v", "0", "-row-mt", "1"]);
            let cpu_used = match config.speed {
                SpeedPreset::Fast => "4",
                SpeedPreset::Balanced => "2",
                SpeedPreset::Best => "1",
            };
            cmd.args(["-cpu-used", cpu_used]);
        }
        "h264_videotoolbox" | "hevc_videotoolbox" => {
            // Apple Silicon supports -q:v 1..100; Intel Macs fall back cleanly to bitrate.
            if cfg!(target_arch = "aarch64") {
                let vt_q = (25.0 + f32::from(q) * 0.65).round().clamp(25.0, 90.0) as u8;
                cmd.args(["-q:v", &vt_q.to_string()]);
            } else {
                let kbps = (1500.0 + f32::from(q) * 180.0).round() as u32;
                cmd.args(["-b:v", &format!("{kbps}k")]);
            }
        }
        name if name.ends_with("_nvenc") => {
            let preset = match config.speed {
                SpeedPreset::Fast => "p3",
                SpeedPreset::Balanced => "p5",
                SpeedPreset::Best => "p7",
            };
            cmd.args([
                "-rc",
                "vbr",
                "-cq",
                &crf.to_string(),
                "-b:v",
                "0",
                "-preset",
                preset,
            ]);
        }
        name if name.ends_with("_qsv") => {
            let preset = match config.speed {
                SpeedPreset::Fast => "veryfast",
                SpeedPreset::Balanced => "medium",
                SpeedPreset::Best => "veryslow",
            };
            cmd.args(["-global_quality", &crf.to_string(), "-preset", preset]);
        }
        "h264_amf" => {
            let qp = crf.to_string();
            cmd.args(["-rc", "cqp", "-qp_i", &qp, "-qp_p", &qp, "-qp_b", &qp]);
        }
        name if name.ends_with("_amf") => {
            // hevc_amf and av1_amf do not accept `-qp_b`.
            let qp = crf.to_string();
            cmd.args(["-rc", "cqp", "-qp_i", &qp, "-qp_p", &qp]);
        }
        name if name.ends_with("_vaapi") => {
            cmd.args(["-rc_mode", "CQP", "-qp", &crf.to_string()]);
        }
        _ => {
            cmd.args(["-crf", &crf.to_string()]);
        }
    }
}

fn append_encoder_speed_preset(cmd: &mut std::process::Command, encoder: &str, speed: SpeedPreset) {
    match encoder {
        "libx264" | "libx265" => {
            let preset = match speed {
                SpeedPreset::Fast => "veryfast",
                SpeedPreset::Balanced => "medium",
                SpeedPreset::Best => "slow",
            };
            cmd.args(["-preset", preset]);
        }
        "libsvtav1" => {
            let preset = match speed {
                SpeedPreset::Fast => "8",
                SpeedPreset::Balanced => "6",
                SpeedPreset::Best => "4",
            };
            cmd.args(["-preset", preset]);
        }
        "libaom-av1" => {
            let cpu_used = match speed {
                SpeedPreset::Fast => "6",
                SpeedPreset::Balanced => "4",
                SpeedPreset::Best => "2",
            };
            cmd.args(["-cpu-used", cpu_used]);
        }
        "libvpx-vp9" => {
            let cpu_used = match speed {
                SpeedPreset::Fast => "4",
                SpeedPreset::Balanced => "2",
                SpeedPreset::Best => "1",
            };
            cmd.args(["-cpu-used", cpu_used, "-row-mt", "1"]);
        }
        name if name.ends_with("_nvenc") => {
            let preset = match speed {
                SpeedPreset::Fast => "p3",
                SpeedPreset::Balanced => "p5",
                SpeedPreset::Best => "p7",
            };
            cmd.args(["-preset", preset]);
        }
        name if name.ends_with("_qsv") => {
            let preset = match speed {
                SpeedPreset::Fast => "veryfast",
                SpeedPreset::Balanced => "medium",
                SpeedPreset::Best => "veryslow",
            };
            cmd.args(["-preset", preset]);
        }
        _ => {}
    }
}

fn append_software_preset(cmd: &mut std::process::Command, encoder: &str, speed: SpeedPreset) {
    if matches!(encoder, "libx264" | "libx265") {
        let preset = match speed {
            SpeedPreset::Fast => "veryfast",
            SpeedPreset::Balanced => "medium",
            SpeedPreset::Best => "slow",
        };
        cmd.args(["-preset", preset]);
    }
}

fn append_audio_args(
    cmd: &mut std::process::Command,
    config: &VideoConfig,
    container: VideoContainer,
) {
    let kbps = config.audio_bitrate_kbps.clamp(64, 512);
    match config.audio_mode {
        AudioMode::Strip => {
            cmd.arg("-an");
        }
        AudioMode::Copy => {
            cmd.args(["-c:a", "copy"]);
        }
        AudioMode::AutoCopy => {
            if container == VideoContainer::Webm {
                cmd.args(["-c:a", "libopus", "-b:a", &format!("{kbps}k")]);
            } else {
                cmd.args(["-c:a", "aac", "-b:a", &format!("{kbps}k")]);
            }
        }
        AudioMode::Aac => {
            // WebM muxer only supports Opus/Vorbis; coerce cleanly to Opus instead of failing.
            if container == VideoContainer::Webm {
                cmd.args(["-c:a", "libopus", "-b:a", &format!("{kbps}k")]);
            } else {
                cmd.args(["-c:a", "aac", "-b:a", &format!("{kbps}k")]);
            }
        }
        AudioMode::Opus => {
            // QuickTime MOV rejects Opus in strict muxers; coerce cleanly to AAC.
            if container == VideoContainer::Mov {
                cmd.args(["-c:a", "aac", "-b:a", &format!("{kbps}k")]);
            } else {
                cmd.args(["-c:a", "libopus", "-b:a", &format!("{kbps}k")]);
            }
        }
        AudioMode::Flac => {
            if container == VideoContainer::Webm {
                cmd.args(["-c:a", "libopus", "-b:a", &format!("{kbps}k")]);
            } else if container == VideoContainer::Mov {
                cmd.args(["-c:a", "alac"]);
            } else {
                cmd.args(["-c:a", "flac"]);
            }
        }
    }
}

/// Extracts a single native-resolution RGBA frame at `timestamp_secs`, killing the underlying
/// FFmpeg process promptly if `cancel` flips while decoding.
pub fn extract_frame_rgba_cancellable(
    path: &Path,
    timestamp_secs: f64,
    cancel: &AtomicBool,
) -> Result<RgbaImage, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut cmd = crate::runtime::tool("ffmpeg");
    cmd.args(["-hide_banner", "-v", "error"]);
    if timestamp_secs > 0.01 {
        cmd.args(["-ss", &format!("{timestamp_secs:.3}")]);
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not run FFmpeg for frame extraction: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("Missing FFmpeg frame stdout pipe")?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or("Missing FFmpeg frame stderr pipe")?;

    let child_arc = Arc::new(Mutex::new(Some(child)));
    let done_watch = Arc::new(AtomicBool::new(false));
    let killed_by_cancel = Arc::new(AtomicBool::new(false));
    let mut png_bytes = Vec::new();
    let mut stderr_text = String::new();

    std::thread::scope(|scope| {
        let child_watch = child_arc.clone();
        let done_flag = done_watch.clone();
        let killed_flag = killed_by_cancel.clone();
        scope.spawn(move || {
            while !done_flag.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    killed_flag.store(true, Ordering::Relaxed);
                    if let Some(ref mut c) = *child_watch.lock().unwrap() {
                        let _ = c.kill();
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let stderr_handle = scope.spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        });

        let _ = stdout.read_to_end(&mut png_bytes);
        done_watch.store(true, Ordering::Relaxed);
        stderr_text = stderr_handle.join().unwrap_or_default();
    });

    let mut child = child_arc.lock().unwrap().take().unwrap();
    if cancel.load(Ordering::Relaxed) || killed_by_cancel.load(Ordering::Relaxed) {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Cancelled".into());
    }
    let status = child
        .wait()
        .map_err(|e| format!("FFmpeg frame wait failed: {e}"))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if !status.success() || png_bytes.is_empty() {
        let err = stderr_text.trim().to_string();
        return Err(if err.is_empty() {
            "Could not extract video frame".into()
        } else {
            err
        });
    }
    image::load_from_memory(&png_bytes)
        .map(|img| img.to_rgba8())
        .map_err(|e| format!("Invalid extracted frame PNG: {e}"))
}

/// Verifies a converted video is non-empty, decodes at least one frame cleanly, and
/// (when `expected_min_duration` is known) wasn't truncated mid-encode.
pub fn verify_encoded_video(path: &Path, expected_min_duration: Option<f64>) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Output video missing: {e}"))?;
    if meta.len() == 0 {
        return Err("Output video is empty (0 bytes)".into());
    }
    let out = crate::runtime::tool("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-frames:v", "1", "-f", "null", "-"])
        .output()
        .map_err(|e| format!("Video verification failed to launch FFmpeg: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("Output video verification failed: {err}"));
    }
    if let Some(min_dur) = expected_min_duration
        && min_dur > 2.0
        && let Some(actual) = probe_duration_via_ffmpeg(path)
        && actual < min_dur * 0.5
    {
        return Err(format!(
            "Output video appears truncated ({actual:.1}s vs expected ~{min_dur:.1}s)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffmpeg_duration_and_encoders() {
        assert_eq!(parse_hms_duration("00:01:23.50"), Some(83.5));
        assert_eq!(parse_hms_duration("12.4"), Some(12.4));
        assert_eq!(parse_hms_duration("N/A"), None);

        let sample = " V....D libx264              libx264 H.264\n A....D aac                  AAC\n V..... hevc_videotoolbox    VideoToolbox\n";
        let parsed = parse_ffmpeg_encoders(sample);
        assert!(parsed.contains("libx264"));
        assert!(parsed.contains("hevc_videotoolbox"));
        assert!(!parsed.contains("aac"));
    }

    #[test]
    fn probes_capabilities_and_encodes_test_clip() {
        let caps = capabilities();
        if !caps.ffmpeg_available {
            return;
        }
        assert!(
            !caps.encoders.is_empty(),
            "expected at least one video encoder"
        );
        let sample = crate::test_image("video/sample.mp4");
        if !sample.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("clip.mp4");
        let cfg = VideoConfig {
            codec: VideoCodec::H264,
            container: VideoContainer::Mp4,
            quality: 70,
            speed: SpeedPreset::Fast,
            ..VideoConfig::default()
        };
        let cancel = AtomicBool::new(false);
        let res = encode_video(&sample, &out, &cfg, true, Some((0.0, 1.0)), &cancel, |_| {});
        assert!(res.is_ok(), "encode_video failed: {res:?}");
        verify_encoded_video(&out, None).unwrap();
        let frame = extract_frame_rgba_cancellable(&out, 0.0, &cancel).unwrap();
        assert!(frame.width() > 0 && frame.height() > 0);
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            extract_frame_rgba_cancellable(&out, 0.0, &cancelled).unwrap_err(),
            "Cancelled"
        );
    }

    #[test]
    fn explicit_fps_cap_and_subtitles_work_with_ffmpeg() {
        let caps = capabilities();
        if !caps.ffmpeg_available {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let srt = dir.path().join("sub.srt");
        std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
        let src = dir.path().join("src60.mkv");
        let gen_ok = crate::runtime::tool("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=60:duration=1",
                "-i",
            ])
            .arg(&srt)
            .args(["-c:v", "libx264", "-c:s", "srt"])
            .arg(&src)
            .status()
            .is_ok_and(|s| s.success());
        if !gen_ok {
            return;
        }

        let out = dir.path().join("out30.mkv");
        let cfg = VideoConfig {
            codec: VideoCodec::H264,
            container: VideoContainer::Mkv,
            quality: 70,
            speed: SpeedPreset::Fast,
            fps_cap: crate::media::encode::VideoFpsCap::Fps30,
            ..VideoConfig::default()
        };
        let cancel = AtomicBool::new(false);
        encode_video(&src, &out, &cfg, true, None, &cancel, |_| {})
            .expect("explicit fps_cap + subtitles must succeed");
        verify_encoded_video(&out, None).unwrap();

        // Confirm subtitle track survived into the converted MKV.
        let probe = crate::runtime::tool("ffmpeg")
            .args(["-hide_banner", "-i"])
            .arg(&out)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&probe.stderr);
        assert!(
            stderr.contains("Subtitle:"),
            "converted MKV lost subtitle track:\n{stderr}"
        );
    }
}
