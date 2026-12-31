//! Flash 模式音频解码与归一化（WAV / PCM / MP3 / M4A / FLAC / OGG → 16kHz 单声道 i16 LE）。
//!
//! 音频时长与体积上限对齐千问官方 `qwen3-asr-flash`：单次最多 5 分钟（300 秒）、原始输入不超过 25 MB。

use std::io::Cursor;

use base64::Engine as _;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// 目标采样率（与 1.7B 精解与 0.6B 对齐器一致）。
pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// 单次音频最大原始字节数（25 MB）。
pub const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
/// 单次音频最大时长（5 分钟 = 300 秒，对齐千问官方 `qwen3-asr-flash`）。
pub const MAX_AUDIO_SECS: f32 = 300.0;
const MAX_TARGET_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) * (MAX_AUDIO_SECS as usize);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    PayloadTooLarge(String),
    InvalidAudio(String),
}

impl AudioError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::PayloadTooLarge(_) => "PayloadTooLarge",
            Self::InvalidAudio(_) => "InvalidParameter",
        }
    }

    pub fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::PayloadTooLarge(_) => (413, "Payload Too Large"),
            Self::InvalidAudio(_) => (400, "Bad Request"),
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::PayloadTooLarge(m) | Self::InvalidAudio(m) => m,
        }
    }
}

/// 解析 `data:<mime>;base64,<payload>` Data URL 或裸 Base64 字符串，并解码为 16kHz 单声道 i16 PCM。
pub fn decode_base64_audio(
    raw: &str,
    format_hint: Option<&str>,
    sample_rate_hint: Option<u32>,
) -> Result<Vec<i16>, AudioError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AudioError::InvalidAudio("audio is empty".into()));
    }
    let (detected_fmt, b64) = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((meta, payload)) = rest.split_once(',') else {
            return Err(AudioError::InvalidAudio("invalid audio data URL".into()));
        };
        let mime = meta.split(';').next().unwrap_or("").trim();
        (mime_to_ext(mime), payload.trim())
    } else {
        (None, trimmed)
    };
    // 粗略上限校验，避免极端超长 Base64 先分配巨大缓冲。
    if b64.len() > (MAX_AUDIO_BYTES * 4 / 3) + 1024 {
        return Err(AudioError::PayloadTooLarge(
            "audio exceeds 25 MB limit".into(),
        ));
    }
    let cleaned: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .map_err(|e| AudioError::InvalidAudio(format!("invalid base64 audio: {e}")))?;
    let fmt = format_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(detected_fmt);
    decode_to_pcm16k(&bytes, fmt, sample_rate_hint)
}

/// 将任意支持的音频字节（WAV / PCM / MP3 / M4A / FLAC / OGG）解码并归一化为 16kHz 单声道 i16 PCM。
pub fn decode_to_pcm16k(
    bytes: &[u8],
    format_hint: Option<&str>,
    sample_rate_hint: Option<u32>,
) -> Result<Vec<i16>, AudioError> {
    if bytes.is_empty() {
        return Err(AudioError::InvalidAudio("audio payload is empty".into()));
    }
    if bytes.len() > MAX_AUDIO_BYTES {
        return Err(AudioError::PayloadTooLarge(
            "audio exceeds 25 MB limit".into(),
        ));
    }

    let norm_fmt = format_hint
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    // 裸 PCM（16-bit LE 单声道）直接按采样率换算。
    if matches!(norm_fmt.as_deref(), Some("pcm") | Some("raw")) {
        let sr = sample_rate_hint.unwrap_or(TARGET_SAMPLE_RATE);
        if sr < 8000 || sr > 192_000 {
            return Err(AudioError::InvalidAudio(format!(
                "unsupported sample_rate: {sr}"
            )));
        }
        if bytes.len() < 2 {
            return Err(AudioError::InvalidAudio("pcm payload too short".into()));
        }
        let mono_f32: Vec<f32> = bytes
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        return finalize_mono_f32(&mono_f32, sr);
    }

    let (mono_f32, src_rate) = decode_container_symphonia(bytes, norm_fmt.as_deref())?;
    finalize_mono_f32(&mono_f32, src_rate)
}

fn decode_container_symphonia(
    bytes: &[u8],
    ext_hint: Option<&str>,
) -> Result<(Vec<f32>, u32), AudioError> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AudioError::InvalidAudio(format!("unsupported or corrupt audio: {e}")))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| AudioError::InvalidAudio("no audio track found".into()))?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let sample_rate = codec_params
        .sample_rate
        .ok_or_else(|| AudioError::InvalidAudio("missing audio sample rate".into()))?;
    if !(8000..=192_000).contains(&sample_rate) {
        return Err(AudioError::InvalidAudio(format!(
            "unsupported sample rate: {sample_rate}"
        )));
    }
    let max_src_samples = ((sample_rate as u64) * (MAX_AUDIO_SECS as u64 + 1)) as usize;

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|e| AudioError::InvalidAudio(format!("audio codec init failed: {e}")))?;

    let mut mono = Vec::<f32>::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => {
                return Err(AudioError::InvalidAudio(format!("audio read error: {e}")));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(e) => {
                return Err(AudioError::InvalidAudio(format!("audio decode error: {e}")));
            }
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let capacity = decoded.capacity() as u64;
        let buf = sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(capacity, spec));
        if buf.capacity() < decoded.frames() * channels {
            *buf = SampleBuffer::<f32>::new(capacity, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();
        if channels == 1 {
            mono.extend_from_slice(samples);
        } else {
            for frame in samples.chunks_exact(channels) {
                let sum: f32 = frame.iter().copied().sum();
                mono.push(sum / channels as f32);
            }
        }
        if mono.len() > max_src_samples {
            return Err(AudioError::PayloadTooLarge(
                "audio duration exceeds 5 minute (300s) limit".into(),
            ));
        }
    }

    if mono.is_empty() {
        return Err(AudioError::InvalidAudio(
            "decoded audio contains no samples".into(),
        ));
    }
    Ok((mono, sample_rate))
}

fn finalize_mono_f32(mono: &[f32], src_rate: u32) -> Result<Vec<i16>, AudioError> {
    let resampled = if src_rate == TARGET_SAMPLE_RATE {
        mono.to_vec()
    } else {
        resample_linear(mono, src_rate, TARGET_SAMPLE_RATE)
    };
    if resampled.len() > MAX_TARGET_SAMPLES {
        return Err(AudioError::PayloadTooLarge(
            "audio duration exceeds 5 minute (300s) limit".into(),
        ));
    }
    Ok(resampled
        .into_iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect())
}

/// 线性重采样（单声道 `f32`：`src_rate` → `dst_rate`）。
fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == dst_rate {
        return input.to_vec();
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    let last = input.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(last);
        let next = (idx + 1).min(last);
        let frac = (pos - idx as f64) as f32;
        out.push(input[idx] * (1.0 - frac) + input[next] * frac);
    }
    out
}

pub fn mime_to_ext(mime: &str) -> Option<&'static str> {
    match mime.to_ascii_lowercase().as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aac" => Some("m4a"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "audio/ogg" | "application/ogg" => Some("ogg"),
        "audio/pcm" | "audio/l16" => Some("pcm"),
        _ => None,
    }
}

/// 将 16kHz `i16` 样本编码为 LE 字节，供 IPC `Audio` 帧分片传输。
pub fn pcm_i16_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_wav(sample_rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let riff_len = 36 + data_len;
        let byte_rate = sample_rate * channels as u32 * 2;
        let block_align = channels * 2;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_wav_and_resamples_stereo_48k_to_16k_mono() {
        // 0.1s @ 48kHz stereo = 4800 frames = 9600 samples
        let mut stereo = Vec::with_capacity(9600);
        for _ in 0..4800 {
            stereo.push(16000i16);
            stereo.push(8000i16);
        }
        let wav = make_wav(48_000, 2, &stereo);
        let pcm = decode_to_pcm16k(&wav, Some("wav"), None).unwrap();
        assert_eq!(pcm.len(), 1600);
        // 混音均值约 12000
        assert!((pcm[800] - 12000).abs() <= 20, "got {}", pcm[800]);
    }

    #[test]
    fn decodes_base64_data_url_wav() {
        let wav = make_wav(16_000, 1, &vec![4000i16; 320]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
        let url = format!("data:audio/wav;base64,{b64}");
        let pcm = decode_base64_audio(&url, None, None).unwrap();
        assert_eq!(pcm.len(), 320);
        assert!((pcm[10] - 4000).abs() <= 5);
    }

    #[test]
    fn decodes_raw_pcm_and_enforces_duration_limit() {
        let pcm_bytes = pcm_i16_to_le_bytes(&vec![1000i16; 1600]);
        let out = decode_to_pcm16k(&pcm_bytes, Some("pcm"), Some(16_000)).unwrap();
        assert_eq!(out.len(), 1600);

        // 超过 300s 拒绝
        let over = vec![0u8; (16_000 * 301) * 2];
        let err = decode_to_pcm16k(&over, Some("pcm"), Some(16_000)).unwrap_err();
        assert_eq!(err.code(), "PayloadTooLarge");
    }
}
