//! ASR-SERVER-491 S3：一路远程会话（设计 §4「远程」列）。
//!
//! 与本机本地实时分支（`main.rs` `is_local_realtime_desired`）同构：预览线程跑
//! `transcribe_streaming_local`、精解线程跑 `localrt_session::run_acc_windows`，事件经
//! [`RemoteComposer`] 合成显示文本；收尾与本机同一路径（`committed + last_window` ⇒ 去口水重复 ⇒
//! 繁简规整）。与本机的差异全部由「角色」带出，不在这里另写判定：
//! - 精解用该终端自己的**远程推理通道**（`create_slot`）⇒ 本机优先让行、不做声纹剔除 / 注册
//!  （`transcribe_acc_ctx` 按通道角色判）；
//! - 预览 `PreviewRole::Remote` ⇒ 自己一份 VAD、关近场门、不读写本机音量沿用；
//! - 不进 `run_pipeline_core` ⇒ 不写本机使用统计、不自动学习词库、不上屏、不做 LLM 格式化
//!  （文字处理见 `text_stage`：内置节点固定开，终端只开关数字规整 / 补标点 / 翻译，S10）。
//! - S9 逐字时间：精解时间在「虚拟时间轴」（各派发片首尾相接，含补零）⇒ 按片映射换算成录音时间；
//!   文字处理（去口水重复 / 繁简规整）改了字 ⇒ `char_times::transfer` 搬运；补不出的标 `estimated`。

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use super::compose::{RemoteComposer, REMOTE_GEN};
use super::frame::{EndPayload, OpenParams, ResultPayload, ResultWord};
use super::text_stage::{self, TextOpts};
use crate::config::{AppConfig, ChineseScript};
use crate::transcription::char_times::{self, CharTime, SliceMap, TsSource};
use crate::transcription::{self, AccEngine, RemoteEngines};
use crate::{apply_authoritative_filler_dedup_with_times, localrt_session, text_normalizer};
use crate::{AccInput, PipelineEvent};

/// 会话结束错误码（见 [`EndPayload::error`]）。
pub(crate) const ERR_INTERNAL: &str = "internal";

/// USER-DIM：将服务端按 `user_id` 存的用户+系统词库与请求附带 `vocabulary` 去重合并（服务端高频词在前）。
pub(super) fn merge_user_vocabulary(user_id: &str, req_vocab: &[String]) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let uid = user_id.trim();
    if !uid.is_empty() {
        match crate::wordbook::db::load_user_words_ordered(uid) {
            Ok(db_words) => {
                for w in db_words {
                    let w = w.trim();
                    if !w.is_empty() && !words.iter().any(|x| x == w) {
                        words.push(w.to_string());
                    }
                }
            }
            Err(e) => {
                log::warn!("[ASR-SERVER-491] load user '{uid}' wordbook failed: {e}");
            }
        }
    }
    for v in req_vocab {
        let v = v.trim();
        if !v.is_empty() && !words.iter().any(|w| w == v) {
            words.push(v.to_string());
        }
    }
    words
}

/// 终端词表（去重保序）⇒ 精解注入串。
///
/// USER-DIM：词库按 `user_id` 存储在服务端，并与请求附带 `vocabulary` 去重合并后注入精解。
pub(super) fn session_terms(vocabulary: &[String]) -> Option<String> {
    let mut words: Vec<String> = Vec::new();
    for v in vocabulary {
        let v = v.trim();
        if !v.is_empty() && !words.iter().any(|w| w == v) {
            words.push(v.to_string());
        }
    }
    let s = transcription::build_hotwords_string(&words);
    (!s.is_empty()).then_some(s)
}

/// S9（T4）：整段兜底补对齐的录音时长上限（秒）。更长的录音退回预览粗略时间。
const WHOLE_ALIGN_MAX_SECS: f32 = 30.0;

/// S9：逐字时间（`None` 补估算，`hi` = 末尾估算上限秒）⇒ 阿里格式逐词。
pub(super) fn result_words(text: &str, times: &[Option<CharTime>], hi: f32) -> Vec<ResultWord> {
    let filled = char_times::fill_missing(times, 0.0, hi);
    char_times::group_words(text, &filled)
        .into_iter()
        .map(|w| ResultWord {
            begin_time: w.begin_ms,
            end_time: w.end_ms,
            text: w.text,
            punctuation: w.punctuation,
            source: w.src.as_str().to_string(),
        })
        .collect()
}

/// 预览帧的估算上限：已知时间里最晚的终点（末尾暂无时间的字挤在它之后，下一帧再更新）。
fn known_end(times: &[Option<CharTime>]) -> f32 {
    times.iter().flatten().fold(0.0, |m, t| m.max(t.end))
}

/// 跑完一路远程会话（阻塞到音频结束且收尾完成）。
///
/// - `audio_rx`：16k 单声道 PCM；发送端全部释放 = 终端说完（`Finish`）。
/// - `cancel`：置位 = 取消（不出终稿）。
/// - `emit`：推送结果（预览反复推、终稿最后推一次）。
/// FLASH-P3-B：说完时的翻译开关（`translate_at_finish`）：未定 / 不翻 / 翻。
pub(crate) const TRANSLATE_UNSET: u8 = 0;
const TRANSLATE_OFF: u8 = 1;
const TRANSLATE_ON: u8 = 2;

pub(crate) fn translate_flag(on: bool) -> u8 {
    if on {
        TRANSLATE_ON
    } else {
        TRANSLATE_OFF
    }
}

/// 终稿阶段最终用的翻译开关：说完时定了就用说完时的，否则用开始时 `run-task` 的。
fn effective_translate(at_start: bool, at_finish: u8) -> bool {
    match at_finish {
        TRANSLATE_ON => true,
        TRANSLATE_OFF => false,
        _ => at_start,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_remote_session(
    engines: &RemoteEngines,
    slot: &AccEngine,
    vad: Option<&transcription::VadSegmenter>,
    config: &AppConfig,
    params: &OpenParams,
    audio_rx: crossbeam_channel::Receiver<Vec<f32>>,
    cancel: Arc<AtomicBool>,
    translate_at_finish: &AtomicU8,
    mut emit: impl FnMut(ResultPayload),
) -> RemoteOutcome {
    let model_dir = transcription::model_dir();
    // FLASH-P0-508：繁简跟终端参数；终端没传 ⇒ 跟服务端本机设置（精解解码与文字收尾同用）。
    let script = match params.traditional {
        Some(true) => ChineseScript::Traditional,
        Some(false) => ChineseScript::Simplified,
        None => config.audio.chinese_script,
    };
    let silence_threshold = config.audio.silence_threshold;
    // 预览打点：远程不另开一份标点模型（CT-Transformer 常驻实例由本机录音线程独占）⇒ 预览无标点；
    // 终稿用 1.7B 原生标点 / 精解线程的进程级标点服务，与本机一致。
    let acc_cfg = transcription::local_stream::AccDispatchConfig::new();
    let effective_vocab = merge_user_vocabulary(&params.user_id, &params.vocabulary);
    let acc_terms = session_terms(&effective_vocab);
    // S10：补标点跟终端参数（精解失败片的兜底打点也一样），不跟本机设置。
    let acc_punct_enabled = params.punctuation;
    let mut opts = TextOpts {
        itn: params.itn,
        punctuation: params.punctuation,
        script,
        model_dir: model_dir.clone(),
        strip_trailing: params.strip_trailing,
        scene: text_stage::scene_from_payload(params.scene.as_ref()),
        // FLASH-P0-513：开翻译时大模型一次做「优化 + 翻译」（见 `text_stage::translate`），原文不再单独过大模型。
        optimize: params.optimize && !params.translate,
        vocabulary: effective_vocab.clone(),
        model_lang: None,
    };
    // 预览线程「设备」标识：只用于近场门的音量沿用判据，远程已关门；带上设备代码便于日志区分。
    let vad_device = format!("remote:{}", params.device_id);

    let (event_tx, event_rx) = crossbeam_channel::unbounded::<PipelineEvent>();
    let (acc_tx, acc_rx) = crossbeam_channel::bounded::<AccInput>(64);
    // `PreviewModel` 是 Sync 包装（裸 recognizer 引用不能跨线程）；进线程后再取内部引用。
    let Some(preview) = engines.preview.as_deref() else {
        log::error!("[ASR-SERVER-491] realtime session called without preview model");
        return RemoteOutcome {
            end: EndPayload {
                error: "mode_mismatch".into(),
                ..Default::default()
            },
            text: String::new(),
        };
    };

    let mut composer = RemoteComposer::default();
    // S9：派发片录音位置（预览线程派发前登记，本线程换算精解时间时读）。
    let slices = Mutex::new(SliceMap::default());
    let slices_ref = &slices;
    // 复用实时 VAD 的有效语音毫秒数（u64::MAX 表示 VAD 不可用，收尾回退整段时长，绝不二次加载重扫）。
    let remote_speech_ms = AtomicU64::new(u64::MAX);
    let remote_speech_ms_ref = &remote_speech_ms;
    let (preview_result, acc_result) = std::thread::scope(|scope| {
        let acc_handle = acc_cfg.enabled.then(|| {
            let cancel_acc = Arc::clone(&cancel);
            let acc_event_tx = event_tx.clone();
            let acc_punct_dir = model_dir.clone();
            let acc_terms = acc_terms.clone();
            scope.spawn(move || {
                localrt_session::run_acc_windows(
                    slot,
                    cancel_acc,
                    acc_rx,
                    acc_terms,
                    acc_punct_dir,
                    acc_punct_enabled,
                    script,
                    acc_event_tx,
                    REMOTE_GEN,
                    params.word_times,
                    params.enhanced_disfluency,
                )
            })
        });

        let preview_tx = event_tx.clone();
        let cancel_prev = Arc::clone(&cancel);
        let preview_handle = scope.spawn(move || {
            let text_tx = preview_tx.clone();
            let commit_tx = preview_tx.clone();
            let acc_tx_long = acc_tx.clone();
            let r = transcription::local_stream::transcribe_streaming_local(
                audio_rx,
                &preview.0,
                Some(&cancel_prev),
                None,
                silence_threshold,
                vad_device.as_str(),
                |display_text, words, tentative| {
                    let _ = text_tx.send(PipelineEvent::StreamingText(
                        REMOTE_GEN,
                        display_text.to_string(),
                        words.to_vec(),
                        tentative,
                    ));
                },
                acc_cfg,
                |idx, committed_len, segs, seg_streaming, seg_ranges, seg_far| {
                    let _ = acc_tx.send(AccInput::Slice((
                        idx,
                        committed_len,
                        segs,
                        seg_streaming,
                        seg_ranges,
                        seg_far,
                    )));
                },
                |pcm_pos| {
                    let _ = acc_tx_long.send(AccInput::LongSilence(pcm_pos));
                },
                |seg_index, committed_len| {
                    let _ = commit_tx.send(PipelineEvent::ReflowCommit {
                        generation: REMOTE_GEN,
                        seg_index,
                        committed_len,
                    });
                },
                transcription::local_stream::PreviewRole::Remote {
                    vad,
                    slices: slices_ref,
                    speech_ms: remote_speech_ms_ref,
                },
            );
            // 预览收尾（= 本机 `StreamingFinalPreview` + `Processing`）：只发信号，音频文本留在返回值里。
            if let Ok((text, _)) = &r {
                let _ = preview_tx.send(PipelineEvent::StreamingFinalPreview(text.clone()));
            }
            r
        });
        // 本线程不持发送端 ⇒ 预览线程与精解线程都结束后，事件通道自然断开、下面的循环退出。
        drop(event_tx);

        for ev in event_rx.iter() {
            if cancel.load(Ordering::Acquire) {
                continue;
            }
            let push = match ev {
                PipelineEvent::StreamingFinalPreview(text) => {
                    composer.final_preview(&text);
                    composer.suppress();
                    true
                }
                mut ev => {
                    // S9：精解时间（虚拟轴）⇒ 录音时间，再交给合成器。
                    if let PipelineEvent::PreviewReflow {
                        acc_times: Some(t), ..
                    } = &mut ev
                    {
                        slices_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map_times(t);
                    }
                    composer.on_event(ev)
                }
            };
            if push {
                // S10：预览单趟过内置节点（同音 / 数字规整 / 关标点全剥 / 繁简）并同步算未稳定字数。
                let (text, times, tentative) = text_stage::apply_preview_with_tentative(
                    composer.display(),
                    composer.display_times(),
                    composer.tentative(),
                    &opts,
                );
                emit(ResultPayload {
                    is_final: false,
                    words: result_words(&text, &times, known_end(&times)),
                    tentative,
                    text,
                    translation: None,
                    ..Default::default()
                });
            }
        }
        (preview_handle.join(), acc_handle.map(|h| h.join()))
    });

    if cancel.load(Ordering::Acquire) {
        return EndPayload::default().into();
    }
    let (preview_text, pcm) = match preview_result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) if e.is::<transcription::NoSpeechError>() => (String::new(), Vec::new()),
        Ok(Err(e)) => {
            log::error!("[ASR-SERVER-491] remote preview failed: {e:#}");
            return EndPayload {
                error: ERR_INTERNAL.into(),
                ..Default::default()
            }
            .into();
        }
        Err(_) => {
            log::error!("[ASR-SERVER-491] remote preview thread panicked");
            return EndPayload {
                error: ERR_INTERNAL.into(),
                ..Default::default()
            }
            .into();
        }
    };
    let (committed, last_window, vp_dropped_all, acc_times, model_lang) = match acc_result {
        Some(Ok((c, lw, _, _, vp, t, lang))) => (c, lw, vp, t, lang),
        Some(Err(_)) => {
            log::error!("[ASR-SERVER-491] remote accuracy worker panicked");
            (String::new(), String::new(), false, None, None)
        }
        None => (String::new(), String::new(), false, None, None),
    };
    // 与本机同一收尾：滑窗终稿去口水重复（带时间戳与增强开关）⇒ 繁简规整。
    // 精解为空（失败 / 无语音）且预览有效 ⇒ 退回预览收尾文本并同样过一遍去口水。
    let t_final_start = std::time::Instant::now();
    let raw_joined = format!("{committed}{last_window}");
    let raw_n = raw_joined.chars().count();
    let mut mapped_acc_times = acc_times.filter(|t| t.len() == raw_n);
    if let Some(t) = mapped_acc_times.as_mut() {
        slices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map_times(t);
    }
    let t_dedup = std::time::Instant::now();
    let (joined, tracked_joined_times) = apply_authoritative_filler_dedup_with_times(
        &raw_joined,
        mapped_acc_times.as_deref(),
        params.enhanced_disfluency,
    );
    let dedup_ms = t_dedup.elapsed().as_secs_f64() * 1000.0;
    let pcm_secs = pcm.len() as f32 / 16000.0;
    // S9：终稿来源文字的逐字录音时间（增强档直出无 Myers diff；兜底前先短路纯口水避免误触发整段 slot.align）。
    let from_accuracy = !joined.trim().is_empty();
    let (final_src, src_times) = if from_accuracy {
        let t = match tracked_joined_times {
            Some(ts) => ts,
            None => {
                let raw_t = mapped_acc_times.unwrap_or_else(|| vec![None; raw_n]);
                if joined == raw_joined {
                    raw_t
                } else {
                    char_times::transfer(&raw_joined, &raw_t, &joined)
                }
            }
        };
        (joined, t)
    } else if vp_dropped_all || !raw_joined.trim().is_empty() {
        // 声纹全剔或精解本身有文字但被去重清为纯口水 ⇒ 直接返回空，绝不回落预览或触发整段强制对齐。
        (String::new(), Vec::new())
    } else {
        // 精解真为空：先做无时间预清理，若本就是纯口水/无效文本则短路，避免白跑一次整段 slot.align。
        let preview_pre = apply_authoritative_filler_dedup_with_times(
            &preview_text,
            None,
            params.enhanced_disfluency,
        )
        .0;
        if preview_pre.trim().is_empty() || !text_normalizer::is_effective_text(&preview_pre) {
            (String::new(), Vec::new())
        } else {
            let raw_t =
                whole_fallback_times(slot, &pcm, &preview_text, &composer, params.word_times);
            let (cleaned, tracked_prev_times) = apply_authoritative_filler_dedup_with_times(
                &preview_text,
                Some(&raw_t),
                params.enhanced_disfluency,
            );
            let t = match tracked_prev_times {
                Some(ts) => ts,
                None if cleaned == preview_text => raw_t,
                None => char_times::transfer(&preview_text, &raw_t, &cleaned),
            };
            (cleaned, t)
        }
    };
    // 繁简规整统一交由 text_stage::apply_final_with 执行一次（非大模型路径全规整、大模型路径只转输出繁简），避免收尾重复转换。
    let text = final_src.trim().to_string();
    let times = if text == final_src {
        src_times
    } else {
        char_times::transfer(&final_src, &src_times, &text)
    };
    // FLASH-P3-B：翻不翻以说完时为准（翻译热键可在录音中途按下）；音频通道已关，终端在关之前就写好了。
    let translate = effective_translate(
        params.translate,
        translate_at_finish.load(Ordering::Acquire),
    );
    // FLASH-P0-513：开翻译时大模型一次做「优化 + 翻译」，原文不再单独过大模型。
    opts.optimize = params.optimize && !translate;
    // 只有终稿取自精解窗口时才传递模型语种标签；走预览兜底时置空、退回字面成分判据。
    opts.model_lang = if from_accuracy { model_lang } else { None };
    // S10：内置节点 + 终端三项参数；要了翻译 ⇒ 另出一份译文（失败不给）。
    let mut extras = text_stage::FinalExtras::default();
    let (text, times) = text_stage::apply_final_with(&text, &times, &opts, config, &mut extras);
    let translation = if translate {
        text_stage::translate(&text, config, &opts, params.optimize)
    } else {
        None
    };
    let chars = text.chars().filter(|c| !c.is_whitespace()).count();
    let hits = wordbook_hits(&effective_vocab, &text);
    if log::log_enabled!(log::Level::Debug) {
        log::debug!(
            "[PERF-DISF] enhanced={} word_times={} optimize={} translate={} raw_chars={} final_chars={} dedup_ms={:.3} final_ms={:.1}",
            params.enhanced_disfluency,
            params.word_times,
            params.optimize,
            translate,
            raw_n,
            chars,
            dedup_ms,
            t_final_start.elapsed().as_secs_f64() * 1000.0
        );
    }
    emit(ResultPayload {
        is_final: true,
        text: text.clone(),
        tentative: 0,
        words: result_words(&text, &times, pcm_secs),
        translation,
        wordbook_hits: hits,
        learn_suggestions: extras.learn_suggestions.clone(),
        optimization_skipped: extras.optimization_skipped.to_string(),
        ..Default::default()
    });
    // USER-DIM：终稿发出后在后台更新该用户的服务端词频计数，并由服务端按现有机制自动观察/晋升系统词条。
    if !params.user_id.trim().is_empty() {
        let uid = params.user_id.trim().to_string();
        let final_text = text.clone();
        let suggestions = extras.learn_suggestions;
        let threshold = config.auto_learn_threshold;
        std::thread::spawn(move || {
            if !final_text.trim().is_empty() {
                if let Err(e) = crate::wordbook::db::record_hits_for_user(&uid, &final_text) {
                    log::warn!("[ASR-SERVER-491] record_hits_for_user({uid}) failed: {e}");
                }
            }
            if !suggestions.is_empty() {
                if let Err(e) =
                    crate::wordbook::learn_suggestions_for_user(&uid, &suggestions, threshold)
                {
                    log::warn!("[ASR-SERVER-491] learn_suggestions_for_user({uid}) failed: {e}");
                }
            }
        });
    }
    // 复用预览线程实时 VAD 已算完的有效语音时长；不再新建 VAD 模型重扫整段音频阻塞 task-finished。
    let measured_speech_ms = remote_speech_ms.load(Ordering::Acquire);
    let speech_ms = if measured_speech_ms != u64::MAX {
        measured_speech_ms
    } else {
        (pcm.len() as u64) * 1000 / 16_000
    };
    RemoteOutcome {
        end: EndPayload {
            error: String::new(),
            audio_secs: pcm.len() as f32 / 16000.0,
            chars,
            speech_ms,
            ..Default::default()
        },
        text,
    }
}

/// FLASH-P2-05：终端词表里出现在终稿中的词（去重保序，空白忽略）。终端拿去记词库命中。
pub(super) fn wordbook_hits(vocabulary: &[String], text: &str) -> Vec<String> {
    let mut hits: Vec<String> = Vec::new();
    for v in vocabulary {
        let v = v.trim();
        if !v.is_empty() && text.contains(v) && !hits.iter().any(|h| h == v) {
            hits.push(v.to_string());
        }
    }
    hits
}

/// S9（T4）：精解为空、终稿退回预览收尾文本时的逐字时间 —— 录音不长 ⇒ 整段强制对齐一次（录音时间轴，
/// 无需换算）；对不上 / 太长 / 终端不要精确逐字时间（`word_times=false`）⇒ 从合成器的显示时间（预览粗略）
/// 搬过来；再没有 ⇒ `None`（输出前补估算）。
fn whole_fallback_times(
    slot: &AccEngine,
    pcm: &[f32],
    text: &str,
    composer: &RemoteComposer,
    word_times: bool,
) -> Vec<Option<CharTime>> {
    if word_times && !text.trim().is_empty() && pcm.len() as f32 / 16000.0 <= WHOLE_ALIGN_MAX_SECS {
        let t_align = std::time::Instant::now();
        let aligned = slot.align(pcm, text);
        if log::log_enabled!(log::Level::Debug) {
            log::debug!(
                "[PERF-ALIGN] whole_fallback ok={} chars={} secs={:.2} ms={:.1}",
                aligned.is_some(),
                text.chars().count(),
                pcm.len() as f32 / 16000.0,
                t_align.elapsed().as_secs_f64() * 1000.0
            );
        }
        if let Some(o) = aligned {
            if o.char_times.len() == text.chars().count() {
                return o
                    .char_times
                    .into_iter()
                    .map(|(begin, end)| {
                        Some(CharTime {
                            begin,
                            end,
                            src: TsSource::Aligned,
                        })
                    })
                    .collect();
            }
        }
    }
    char_times::transfer(composer.display(), composer.display_times(), text)
}

/// 一路远程会话的结果：`end` 回网关（含已算好的 `speech_ms`）；终稿文本留给统计（S5）。
#[derive(Default)]
pub(crate) struct RemoteOutcome {
    pub end: EndPayload,
    pub text: String,
}

impl From<EndPayload> for RemoteOutcome {
    fn from(end: EndPayload) -> Self {
        Self {
            end,
            text: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ct(b: f32, e: f32, src: TsSource) -> Option<CharTime> {
        Some(CharTime {
            begin: b,
            end: e,
            src,
        })
    }

    /// 各词 `text + punctuation` 依次拼接 == 原文（电脑客户端词表与文本逐字对齐的前提）。
    fn joined(words: &[ResultWord]) -> String {
        words
            .iter()
            .map(|w| format!("{}{}", w.text, w.punctuation))
            .collect()
    }

    /// S9：混合中文 / 英文 / 数字 / 标点（含开头标点、连续标点、空白）⇒ 词表拼回原文；时间全缺也成立。
    #[test]
    fn s9_result_words_concat_equals_text() {
        for text in [
            "你好，world 2026年！",
            "Hello, 世界。",
            "，开头标点也要保留",
            "结尾是省略号……",
            "a1b2 c3",
            "纯中文没有标点",
            "“引号”和（括号）",
            "12:30 开会",
            "！！！",
        ] {
            let n = text.chars().count();
            // 全部缺时间 ⇒ 补成估算，词表照样拼回原文。
            let w = result_words(text, &vec![None; n], 3.0);
            assert_eq!(joined(&w), text, "全缺时间 text={text:?}");
            assert!(
                w.iter().all(|w| w.source == "estimated"),
                "全缺 ⇒ 全 estimated：{w:?}"
            );
            // 逐字都有对齐时间。
            let times: Vec<_> = (0..n)
                .map(|i| ct(i as f32 * 0.1, (i + 1) as f32 * 0.1, TsSource::Aligned))
                .collect();
            let w = result_words(text, &times, 9.9);
            assert_eq!(joined(&w), text, "全有时间 text={text:?}");
            assert!(w.iter().all(|w| w.source == "aligned"));
            // 词时间单调（begin <= end）。
            assert!(w.iter().all(|w| w.begin_time <= w.end_time), "{w:?}");
        }
    }

    /// S9：`None` 的字补成 `estimated`，已知字保留原来源；中间缺的字夹在相邻已知字之间。
    #[test]
    fn s9_result_words_none_gets_estimated_and_known_kept() {
        // 「甲乙丙」：乙无时间，夹在甲终点 0.2s 与丙起点 0.6s 之间。
        let times = vec![
            ct(0.1, 0.2, TsSource::Aligned),
            None,
            ct(0.6, 0.8, TsSource::Rough),
        ];
        let w = result_words("甲乙丙", &times, 5.0);
        assert_eq!(w.len(), 3);
        assert_eq!((w[0].begin_time, w[0].end_time), (100, 200));
        assert_eq!(w[0].source, "aligned");
        assert_eq!(w[1].source, "estimated");
        assert!(w[1].begin_time >= 200 && w[1].end_time <= 600, "{:?}", w[1]);
        assert_eq!((w[2].begin_time, w[2].end_time), (600, 800));
        assert_eq!(w[2].source, "rough");
        // 英文连写词取各字最差来源。
        let times = vec![
            ct(0.0, 0.1, TsSource::Aligned),
            ct(0.1, 0.2, TsSource::Rough),
            ct(0.2, 0.3, TsSource::Aligned),
        ];
        let w = result_words("abc", &times, 1.0);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].text, "abc");
        assert_eq!(w[0].source, "rough", "词来源 = 各字最差");
        assert_eq!((w[0].begin_time, w[0].end_time), (0, 300));
    }

    /// S9：末尾缺时间的字以 `hi` 为终点；空文本 ⇒ 空词表。
    #[test]
    fn s9_result_words_tail_uses_hi_and_empty_text() {
        let times = vec![ct(0.0, 0.5, TsSource::Aligned), None, None];
        let w = result_words("甲乙丙", &times, 2.5);
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].end_time, 500);
        assert_eq!(w[1].begin_time, 500);
        assert_eq!(w[2].end_time, 2500, "末尾估算以 hi 为终点");
        assert!(result_words("", &[], 1.0).is_empty());
    }

    /// S9：`known_end` = 已知时间里最晚的终点；全缺 / 空 ⇒ 0。
    #[test]
    fn s9_known_end() {
        assert_eq!(known_end(&[]), 0.0);
        assert_eq!(known_end(&[None, None]), 0.0);
        let t = [
            ct(0.0, 1.5, TsSource::Aligned),
            None,
            ct(1.0, 2.25, TsSource::Rough),
            ct(0.5, 0.75, TsSource::Estimated),
        ];
        assert_eq!(known_end(&t), 2.25, "取最大终点，不看顺序");
    }

    // ─── TEST-SYNC-491 / S10 护栏 4-5 ──────────────────────────────────────

    /// S10 护栏 4（源码）：`session.rs` 生产区参数接线 + 节点调用次数。
    /// - `acc_punct_enabled = params.punctuation`（补标点跟终端参数，不跟本机 config）；
    /// - `apply_preview` 恰 1 次、`preview_tentative` 恰 1 次、`apply_final` 恰 1 次；
    /// - `translate` 只出现在 `if translate` 分支内（FLASH-P3-B：`translate` = 说完时为准的开关）。
    #[test]
    fn s10_session_param_wiring_and_call_counts() {
        let src = include_str!("session.rs");
        let prod = crate::guard_prod_lines::prod_lines_excluding_cfg_test(src);

        // 1. acc_punct_enabled = params.punctuation（锚点拆开防自匹配）。
        let acc_punct = concat!("let acc_punct_enabled = ", "params.punctuation");
        assert!(
            prod.iter().any(|l| l.contains(acc_punct)),
            "生产区应有 {acc_punct}"
        );

        // 2. 节点调用次数：apply_preview_with_tentative / apply_final_with 各恰 1 次。
        let apply_preview = concat!("text_stage::", "apply_preview_with_tentative", "(");
        // FLASH-P2-05：会话改调 `apply_final_with`（同一节点链 + 附带产物）。
        let apply_final = concat!("text_stage::", "apply_final_with", "(");
        let n_preview = prod.iter().filter(|l| l.contains(apply_preview)).count();
        let n_final = prod.iter().filter(|l| l.contains(apply_final)).count();
        assert_eq!(n_preview, 1, "{apply_preview} 应恰 1 次，实际 {n_preview}");
        assert_eq!(n_final, 1, "{apply_final} 应恰 1 次，实际 {n_final}");

        // 3. translate 只在 `if translate` 分支内：
        //    找到 translate 调用行，向上回溯应能看到 `if translate`（说完时为准的开关）。
        let translate_call = concat!("text_stage::", "translate", "(");
        let lines: Vec<&String> = prod.iter().collect();
        let pos = lines
            .iter()
            .position(|l| l.contains(translate_call))
            .expect("生产区应有 translate 调用");
        // 回溯 10 行找 if translate。
        let lo = pos.saturating_sub(10);
        let found = lines[lo..=pos]
            .iter()
            .any(|l| l.contains(concat!("if ", "translate {")));
        assert!(
            found,
            "{translate_call} 必须在 if translate 分支内（向上回溯 10 行未找到）"
        );
    }

    /// S10 护栏 5（源码）：`session.rs` 生产区不得引用 `run_pipeline_core`。
    /// 该名字出现在文件顶部 doc 注释里 —— 扫描时先剔除 `//` 注释行。
    #[test]
    fn s10_session_prod_no_run_pipeline_core() {
        let src = include_str!("session.rs");
        let prod = crate::guard_prod_lines::prod_lines_excluding_cfg_test(src);
        let needle = concat!("run_", "pipeline_", "core");
        let code_only: Vec<&String> = prod
            .iter()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect();
        let hits: Vec<&String> = code_only
            .iter()
            .copied()
            .filter(|l| l.contains(needle))
            .collect();
        assert!(
            hits.is_empty(),
            "session.rs 生产区代码不得引用 {needle}，命中行: {hits:?}"
        );
    }

    /// USER-DIM（源码 + 行为）：合并该用户服务端词库与请求 `vocabulary`，去重保序、空白忽略。
    #[test]
    fn session_terms_only_terminal_vocabulary() {
        let src = include_str!("session.rs");
        let prod = crate::guard_prod_lines::prod_lines_excluding_cfg_test(src);
        let open = concat!("Wordbook::", "open");
        assert!(
            !prod.iter().any(|l| l.contains(open)),
            "会话不得直接打开本机单用户 Wordbook::open 缓存"
        );
        assert_eq!(session_terms(&[]), None);
        let v: Vec<String> = ["飞音", " ", "飞音", "LiveKit"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let got = session_terms(&v).expect("有词条");
        assert_eq!(
            got,
            transcription::build_hotwords_string(&["飞音".to_string(), "LiveKit".to_string()])
        );
    }

    /// FLASH-P0-513（源码）：每段最多一次大模型调用 —— 开翻译时原文不过大模型（`optimize` 让给译文）；
    /// 译文引擎跟终端输出优化开关（开 ⇒ 大模型一次「优化 + 翻译」，关 ⇒ 离线）。
    #[test]
    fn translation_uses_optimize_switch_single_llm_call() {
        let src = include_str!("session.rs");
        let prod = crate::guard_prod_lines::prod_lines_excluding_cfg_test(src).join(
            "
",
        );
        let compact: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(compact.contains("optimize:params.optimize&&!params.translate,"));
        // FLASH-P3-B：终稿前按说完时的翻译开关重算（翻译热键可在录音中途按下）。
        assert!(compact.contains(
            "lettranslate=effective_translate(params.translate,translate_at_finish.load(Ordering::Acquire),);"
        ));
        assert!(compact.contains("opts.optimize=params.optimize&&!translate;"));
        assert!(compact.contains("text_stage::translate(&text,config,&opts,params.optimize)"));
        let ts = include_str!("text_stage.rs");
        let body = ts
            .split("pub(crate) fn translate(")
            .nth(1)
            .expect("translate 锚点");
        let body: String = body
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(600)
            .collect();
        assert!(
            body.contains("ifvia_llm&&crate::should_try_llm_translate("),
            "{body}"
        );
    }

    /// FLASH-P2-05：词库命中 = 终端词表里出现在终稿中的词，去重保序、空白忽略。
    #[test]
    fn wordbook_hits_from_terminal_vocabulary() {
        let v: Vec<String> = ["飞音", "LiveKit", "飞音", " ", "没出现"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            wordbook_hits(&v, "用飞音接 LiveKit，飞音很好用"),
            vec!["飞音".to_string(), "LiveKit".to_string()]
        );
        assert!(wordbook_hits(&v, "").is_empty());
    }

    /// FLASH-P3-B：说完时定了就以说完时为准，没定沿用开始时。
    #[test]
    fn translate_decided_at_finish_overrides_start() {
        assert!(!effective_translate(false, TRANSLATE_UNSET));
        assert!(effective_translate(true, TRANSLATE_UNSET));
        assert!(
            effective_translate(false, translate_flag(true)),
            "录音中途按了翻译键"
        );
        assert!(!effective_translate(true, translate_flag(false)));
    }
}
