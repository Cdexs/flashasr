//! Flash 极速转写会话执行器（整段音频一次性识别，无实时预览、无声纹）。
//!
//! 流程：
//! 1. 收齐整段 16kHz 单声道 `f32` PCM（由前台完成格式解码与 5 分钟 / 25 MB 上限校验）；
//! 2. 用 Silero VAD 获取语音区间（不可用时按 20s 固定切分），在 20s 单窗预算内合并相邻短段并加 200ms padding；
//! 3. 逐段调用 Qwen3-ASR 1.7B 精解（支持可选 `language` 提示 + `context`/词库注入）；
//! 4. 仅在 `params.word_times == true` 时调用 0.6B 强制对齐器生成毫秒级字时间码（`false` 时零对齐开销）；
//! 5. 复用既有终稿文字处理管线（去口水/结巴、同音纠错、ITN、中文主导保留原生标点、可选 LLM 优化与翻译）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::frame::{EndPayload, FlashSentence, OpenParams, ResultPayload};
use super::session::{self, RemoteOutcome};
use super::text_stage::{self, TextOpts};
use crate::config::{AppConfig, ChineseScript};
use crate::transcription::char_times::{self, CharTime, TsSource};
use crate::transcription::llama_asr::DecodeAssist;
use crate::transcription::{self, AccEngine, Transcriber};
use crate::{punctuation, text_normalizer};

const SAMPLE_RATE: usize = 16_000;
/// 单段音频上限（20s = 320,000 samples），保证在 1.7B 单窗 KV 预算内且不截断。
const MAX_SEG_SAMPLES: usize = 20 * SAMPLE_RATE;
/// 短段之间允许合并的静音上限（1.2s）。
const MAX_MERGE_GAP_SAMPLES: usize = 19_200;
/// 段前后保护 padding（200ms = 3200 samples）。
const PAD_SAMPLES: usize = 3200;

/// 规范化请求中的语种提示到 Qwen3 官方语种名；未知或空 ⇒ `None`（自动检测）。
pub(crate) fn language_hint_to_qwen3(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "zh" | "zh-cn" | "zh-hans" | "zh-hant" | "zh-tw" | "chinese" | "中文" | "汉语" => {
            Some("Chinese")
        }
        "en" | "en-us" | "en-gb" | "english" | "英文" | "英语" => Some("English"),
        "ja" | "jp" | "japanese" | "日语" | "日文" | "日本語" => Some("Japanese"),
        "ko" | "kr" | "korean" | "韩语" | "韩文" => Some("Korean"),
        _ => None,
    }
}

/// 将 VAD 原始语音区间规划为适合 1.7B 精解的分段列表 `[(start_sample, end_sample)]`。
///
/// - 短音频（总长 ≤ 20s 且存在有效语音）：合并为单段（带首尾 padding），一次直出无接缝；
/// - 长音频：在 20s 预算内合并相邻语音段；超长单段按 20s 均匀切分，避免触及上下文上限。
pub(crate) fn plan_flash_segments(
    raw_ranges: &[(usize, usize)],
    total_samples: usize,
) -> Vec<(usize, usize)> {
    if total_samples == 0 {
        return Vec::new();
    }
    if raw_ranges.is_empty() {
        return Vec::new();
    }
    let mut cleaned: Vec<(usize, usize)> = raw_ranges
        .iter()
        .filter_map(|&(s, e)| {
            let s = s.min(total_samples);
            let e = e.min(total_samples);
            (e > s).then_some((s, e))
        })
        .collect();
    if cleaned.is_empty() {
        return Vec::new();
    }
    cleaned.sort_by_key(|r| r.0);

    // 若首尾有效语音跨度 + padding 仍在 20s 内，直接整段一次送入 1.7B，质量最好、速度最快。
    let first_s = cleaned.first().unwrap().0.saturating_sub(PAD_SAMPLES);
    let last_e = (cleaned.last().unwrap().1 + PAD_SAMPLES).min(total_samples);
    if last_e.saturating_sub(first_s) <= MAX_SEG_SAMPLES {
        return vec![(first_s, last_e)];
    }

    // 合并相邻语音区间（不超 MAX_SEG_SAMPLES 且静音间隔不超过 MAX_MERGE_GAP_SAMPLES）。
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in cleaned {
        if let Some(last) = merged.last_mut() {
            let gap = s.saturating_sub(last.1);
            let combined_len = e.max(last.1).saturating_sub(last.0);
            if gap <= MAX_MERGE_GAP_SAMPLES && combined_len + PAD_SAMPLES * 2 <= MAX_SEG_SAMPLES {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    // 添加 padding 并对超过 20s 的超长连续段按固定上限切分。
    let mut out = Vec::new();
    for (s, e) in merged {
        let ps = s.saturating_sub(PAD_SAMPLES);
        let pe = (e + PAD_SAMPLES).min(total_samples);
        let mut cur = ps;
        while cur < pe {
            let next = (cur + MAX_SEG_SAMPLES).min(pe);
            if next > cur {
                out.push((cur, next));
            }
            cur = next;
        }
    }
    out
}

/// VAD 不可用时的兜底分段：按 20s 均匀切分整段音频。
fn fallback_fixed_segments(total_samples: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut cur = 0;
    while cur < total_samples {
        let next = (cur + MAX_SEG_SAMPLES).min(total_samples);
        out.push((cur, next));
        cur = next;
    }
    out
}

/// 组装 1.7B 的 system 上下文：合并用户传入 `context` 与合并后词库热词。
fn build_flash_system(context: &str, terms: Option<&str>) -> Option<String> {
    let ctx = context.trim();
    let t = terms.map(str::trim).filter(|s| !s.is_empty());
    match (ctx.is_empty(), t) {
        (true, None) => None,
        (false, None) => Some(ctx.to_string()),
        (true, Some(terms_str)) => Some(terms_str.to_string()),
        (false, Some(terms_str)) => Some(format!("{ctx}\n{terms_str}")),
    }
}

/// 判断拼接两段文本时是否需要补一个空格（避免相邻英文/数字粘连）。
fn needs_space_between(left: &str, right: &str) -> bool {
    let Some(lc) = left.chars().last() else {
        return false;
    };
    let Some(rc) = right.chars().next() else {
        return false;
    };
    lc.is_ascii_alphanumeric() && rc.is_ascii_alphanumeric()
}

pub(crate) fn run_flash_session(
    slot: &AccEngine,
    vad: Option<&transcription::VadSegmenter>,
    config: &AppConfig,
    params: &OpenParams,
    audio_rx: crossbeam_channel::Receiver<Vec<f32>>,
    cancel: Arc<AtomicBool>,
    mut emit: impl FnMut(ResultPayload),
) -> RemoteOutcome {
    let mut pcm = Vec::<f32>::new();
    while let Ok(chunk) = audio_rx.recv() {
        if cancel.load(Ordering::Acquire) {
            return RemoteOutcome::default();
        }
        pcm.extend_from_slice(&chunk);
    }
    if cancel.load(Ordering::Acquire) {
        return RemoteOutcome::default();
    }
    let audio_secs = pcm.len() as f32 / SAMPLE_RATE as f32;
    if pcm.is_empty() {
        emit(ResultPayload {
            is_final: true,
            ..Default::default()
        });
        return RemoteOutcome {
            end: EndPayload {
                audio_secs: 0.0,
                ..Default::default()
            },
            text: String::new(),
        };
    }

    let model_dir = transcription::model_dir();
    let script = match params.traditional {
        Some(true) => ChineseScript::Traditional,
        Some(false) => ChineseScript::Simplified,
        None => config.audio.chinese_script,
    };
    let effective_vocab = session::merge_user_vocabulary(&params.user_id, &params.vocabulary);
    let terms = session::session_terms(&effective_vocab);
    let system = build_flash_system(&params.context, terms.as_deref());
    let lang_hint = language_hint_to_qwen3(&params.language);

    let (segments, speech_ms) = match vad {
        Some(v) => {
            let ranges = v.speech_ranges(&pcm);
            let sms = transcription::speech_ms_from_ranges(&ranges);
            let segs = plan_flash_segments(&ranges, pcm.len());
            (segs, sms)
        }
        None => {
            let segs = fallback_fixed_segments(pcm.len());
            let sms = (audio_secs * 1000.0).round() as u64;
            (segs, sms)
        }
    };

    if segments.is_empty() {
        emit(ResultPayload {
            is_final: true,
            ..Default::default()
        });
        return RemoteOutcome {
            end: EndPayload {
                audio_secs,
                chars: 0,
                speech_ms: 0,
                decode_ms: 0,
                align_ms: 0,
                ..Default::default()
            },
            text: String::new(),
        };
    }

    let mut sentences: Vec<FlashSentence> = Vec::with_capacity(segments.len());
    let mut full_text = String::new();
    let mut all_words = Vec::new();
    let mut learn_suggestions = Vec::new();
    let mut optimization_skipped = String::new();
    let mut lang_weights: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut total_decode_ms: u64 = 0;
    let mut total_align_ms: u64 = 0;

    for (seg_idx, (s_start, s_end)) in segments.into_iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return RemoteOutcome::default();
        }
        let seg_pcm = &pcm[s_start..s_end];
        let seg_start_s = s_start as f32 / SAMPLE_RATE as f32;
        let seg_end_s = s_end as f32 / SAMPLE_RATE as f32;

        let t_dec = Instant::now();
        let decode_out = match slot.decode(
            seg_pcm,
            system.as_deref(),
            lang_hint,
            None,
            DecodeAssist::default(),
        ) {
            Ok(o) => o,
            Err(e) => {
                log::warn!("[FLASH-ASR] segment #{seg_idx} decode failed: {e:#}");
                continue;
            }
        };
        total_decode_ms += t_dec.elapsed().as_millis() as u64;

        let (raw_text, seg_lang) =
            Transcriber::strip_asr_special_tokens_lang(decode_out.raw.trim());
        if raw_text.trim().is_empty() {
            continue;
        }
        let seg_norm = text_normalizer::normalize_text_for_language(raw_text.trim(), script);
        let raw_chars = seg_norm.chars().count();

        if let Some(ref lang) = seg_lang {
            let w = seg_norm
                .chars()
                .filter(|c| !c.is_whitespace() && !punctuation::is_punctuation(*c))
                .count();
            if w > 0 {
                *lang_weights.entry(lang.clone()).or_insert(0) += w;
            }
        }

        // 仅在请求需要逐词时间码时调用 0.6B 强制对齐器；否则零对齐开销。
        let seg_raw_times: Vec<Option<CharTime>> = if params.word_times {
            let t_al = Instant::now();
            let aligned = slot.align(seg_pcm, &seg_norm);
            total_align_ms += t_al.elapsed().as_millis() as u64;
            match aligned {
                Some(a) if a.char_times.len() == raw_chars => a
                    .char_times
                    .into_iter()
                    .map(|(b, e)| {
                        Some(CharTime {
                            begin: seg_start_s + b,
                            end: seg_start_s + e,
                            src: TsSource::Aligned,
                        })
                    })
                    .collect(),
                _ => vec![None; raw_chars],
            }
        } else {
            vec![None; raw_chars]
        };

        // 复用去口水 / 结巴管线（支持 enhanced_disfluency）。
        let (deduped, tracked_times) = crate::apply_authoritative_filler_dedup_with_times(
            &seg_norm,
            if params.word_times {
                Some(seg_raw_times.as_slice())
            } else {
                None
            },
            params.enhanced_disfluency,
        );
        if deduped.trim().is_empty() {
            continue;
        }
        let dedup_times = if params.word_times {
            match tracked_times {
                Some(ts) => ts,
                None if deduped == seg_norm => seg_raw_times,
                None => char_times::transfer(&seg_norm, &seg_raw_times, &deduped),
            }
        } else {
            vec![None; deduped.chars().count()]
        };

        // 复用既有终稿处理链（同音 / ITN / 中文主导保留原生标点 / 可选 LLM 输出优化 / 标点收尾）。
        let opts = TextOpts {
            itn: params.itn,
            punctuation: params.punctuation,
            script,
            model_dir: model_dir.clone(),
            strip_trailing: params.strip_trailing,
            // 开翻译时不在单段原文单独过大模型，避免双重调用。
            optimize: params.optimize && !params.translate,
            scene: text_stage::scene_from_payload(params.scene.as_ref()),
            vocabulary: effective_vocab.clone(),
            model_lang: seg_lang.clone(),
        };
        let mut extras = text_stage::FinalExtras::default();
        let (final_seg, final_times) =
            text_stage::apply_final_with(&deduped, &dedup_times, &opts, config, &mut extras);
        if final_seg.trim().is_empty() {
            continue;
        }
        for s in extras.learn_suggestions {
            if !learn_suggestions.contains(&s) {
                learn_suggestions.push(s);
            }
        }
        if optimization_skipped.is_empty() && !extras.optimization_skipped.is_empty() {
            optimization_skipped = extras.optimization_skipped.to_string();
        }

        let words = if params.word_times {
            session::result_words(&final_seg, &final_times, seg_end_s)
        } else {
            Vec::new()
        };
        let (begin_ms, end_ms) = if let (Some(first), Some(last)) = (words.first(), words.last()) {
            (first.begin_time, last.end_time)
        } else {
            (
                (seg_start_s * 1000.0).round() as i64,
                (seg_end_s * 1000.0).round() as i64,
            )
        };

        if needs_space_between(&full_text, &final_seg) {
            full_text.push(' ');
        }
        full_text.push_str(&final_seg);
        if params.word_times {
            all_words.extend(words.iter().cloned());
        }
        sentences.push(FlashSentence {
            sentence_id: sentences.len() + 1,
            begin_time: begin_ms,
            end_time: end_ms,
            text: final_seg,
            words,
        });
    }

    let dominant_lang = lang_weights
        .into_iter()
        .max_by(|(la, wa), (lb, wb)| wa.cmp(wb).then_with(|| lb.cmp(la)))
        .map(|(l, _)| l)
        .unwrap_or_default();

    let translation = if params.translate && !full_text.trim().is_empty() {
        let tr_opts = TextOpts {
            itn: params.itn,
            punctuation: params.punctuation,
            script,
            model_dir,
            strip_trailing: params.strip_trailing,
            optimize: false,
            scene: text_stage::scene_from_payload(params.scene.as_ref()),
            vocabulary: effective_vocab.clone(),
            model_lang: (!dominant_lang.is_empty()).then_some(dominant_lang.clone()),
        };
        text_stage::translate(&full_text, config, &tr_opts, params.optimize)
    } else {
        None
    };

    let hits = session::wordbook_hits(&effective_vocab, &full_text);
    let chars = full_text.chars().filter(|c| !c.is_whitespace()).count();

    emit(ResultPayload {
        is_final: true,
        text: full_text.clone(),
        tentative: 0,
        words: all_words,
        translation,
        wordbook_hits: hits,
        learn_suggestions,
        optimization_skipped,
        language: dominant_lang,
        sentences,
    });

    RemoteOutcome {
        end: EndPayload {
            error: String::new(),
            audio_secs,
            chars,
            speech_ms,
            decode_ms: total_decode_ms,
            align_ms: total_align_ms,
        },
        text: full_text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_hint_maps_common_codes() {
        assert_eq!(language_hint_to_qwen3("zh"), Some("Chinese"));
        assert_eq!(language_hint_to_qwen3("zh-CN"), Some("Chinese"));
        assert_eq!(language_hint_to_qwen3("en"), Some("English"));
        assert_eq!(language_hint_to_qwen3("JA"), Some("Japanese"));
        assert_eq!(language_hint_to_qwen3("ko"), Some("Korean"));
        assert_eq!(language_hint_to_qwen3(""), None);
        assert_eq!(language_hint_to_qwen3("auto"), None);
    }

    #[test]
    fn short_audio_merges_into_single_segment_with_padding() {
        // 10s total, two speech regions [1s..3s] and [5s..8s]
        let total = 10 * SAMPLE_RATE;
        let segs = plan_flash_segments(&[(16_000, 48_000), (80_000, 128_000)], total);
        assert_eq!(segs, vec![(16_000 - PAD_SAMPLES, 128_000 + PAD_SAMPLES)]);
    }

    #[test]
    fn long_audio_splits_at_20s_budget() {
        // 50s continuous speech -> 3 chunks (20s, 20s, 10s)
        let total = 50 * SAMPLE_RATE;
        let segs = plan_flash_segments(&[(0, total)], total);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0], (0, 20 * SAMPLE_RATE));
        assert_eq!(segs[1], (20 * SAMPLE_RATE, 40 * SAMPLE_RATE));
        assert_eq!(segs[2], (40 * SAMPLE_RATE, 50 * SAMPLE_RATE));
    }

    #[test]
    fn empty_ranges_return_empty() {
        assert!(plan_flash_segments(&[], 16_000).is_empty());
        assert!(plan_flash_segments(&[(0, 100)], 0).is_empty());
    }
}
