//! 增强版口水词 / 结巴 / 重复字词清理模块（方案 A + B：规则分层 + 拼音前缀 + 可选 `CharTime` 停顿特征）。
//!
//! 设计约束：
//! - 纯函数、无 IO、无新增模型、幂等收敛；
//! - `DisfluencyMode::Conservative` 完全委托给 [`crate::text_normalizer::strip_fillers_conservative`]，
//!   保证未开启增强开关的存量终端与默认行为逐位零回归；
//! - `DisfluencyMode::Enhanced`（由协议参数 `parameters.feiyin.enhanced_disfluency` 控制）覆盖：
//!   1. 句前、句中（逗号后/双侧隔离/纯犹豫音）、句尾纯犹豫语气词（严格保护 `啊/吧/呀/呢/啦/嘛/额外/余额` 等实义词）；
//!   2. 记录被摘犹豫词的桥接位置（`filler_before`）与 `CharTime` 停顿/拖音信号，解决夹杂口水词的重复断裂；
//!   3. 分层结巴折叠：加载中/日/韩/英叠词与拟声拟态保护词表（strong 恒保护 / weak 无停顿无桥接保护），
//!      对未受保护的单字 2 连叠与 ≥3 连叠执行折叠；
//!   4. 增强整段重复与「说一半重说」（支持桥接/停顿前缀及中文同音末字拼音前缀）；
//!   5. 清理折叠后残留的多余逗号、句首/句尾孤立逗号与多余空格。
//!
//! 性能设计：
//! - 零堆分配 `Unit` 视图（直接索引 `chars: &[char]`），消除每字 `String` 分配；
//! - 复用 `units` 与 `deleted` 缓冲，仅在上一 Pass 确实删字时才重建；
//! - 拼音懒查：仅在 `prefix_matches` 前 `k-1` 字完全匹配且末字不同时查询末字拼音；
//! - `clean_disfluencies_with_times` 直接输出内部 `deleted` 掩码保留的精确 `CharTime`，绕过外部 Myers diff。

use pinyin::ToPinyin;

#[path = "disfluency/lexicon.rs"]
mod lexicon;

use crate::text_normalizer::strip_fillers_conservative;
use crate::transcription::char_times::CharTime;

/// 去口水 / 结巴 / 重复词策略档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisfluencyMode {
    /// 保留原有保守策略（`strip_fillers_conservative`），默认档位。
    #[default]
    Conservative,
    /// 启用 A + B 增强策略。
    Enhanced,
}

/// 增强处理参数。
#[derive(Debug, Clone, Copy)]
pub struct DisfluencyConfig {
    pub mode: DisfluencyMode,
    /// 相邻字/词间视为「明显犹豫停顿」的最小间隔（毫秒）。
    pub stutter_gap_ms: f32,
    /// 单字视为「犹豫拖音」的最小时长（毫秒）。
    pub prolong_char_ms: f32,
    /// 是否启用中文末字同音拼音前缀重说折叠。
    pub phonetic_restart: bool,
}

impl Default for DisfluencyConfig {
    fn default() -> Self {
        Self {
            mode: DisfluencyMode::Conservative,
            stutter_gap_ms: 180.0,
            prolong_char_ms: 300.0,
            phonetic_restart: true,
        }
    }
}

impl DisfluencyConfig {
    pub fn from_enabled(enhanced: bool) -> Self {
        Self {
            mode: if enhanced {
                DisfluencyMode::Enhanced
            } else {
                DisfluencyMode::Conservative
            },
            ..Self::default()
        }
    }
}

/// 统一入口：支持可选逐字时间，返回清理后的文本。
pub fn clean_disfluencies(
    text: &str,
    times: Option<&[Option<CharTime>]>,
    cfg: &DisfluencyConfig,
) -> String {
    if text.is_empty() {
        return String::new();
    }
    match cfg.mode {
        DisfluencyMode::Conservative => strip_fillers_conservative(text),
        DisfluencyMode::Enhanced => clean_enhanced_tracked(text, times, cfg, false).0,
    }
}

/// 增强路径直出精确逐字时间（绕过事后 Myers diff）。
///
/// - `DisfluencyMode::Enhanced`：返回 `Some(times)`（长度恒等于输出字符数，仅在输入 `times` 有效时返回 `Some`）；
/// - `DisfluencyMode::Conservative`：返回 `None`，由调用方在文本有变时沿用既有 `char_times::transfer`，确保默认档逐位零回归。
pub(crate) fn clean_disfluencies_with_times(
    text: &str,
    times: Option<&[Option<CharTime>]>,
    cfg: &DisfluencyConfig,
) -> (String, Option<Vec<Option<CharTime>>>) {
    if text.is_empty() {
        let empty_times = matches!(cfg.mode, DisfluencyMode::Enhanced)
            .then(|| times.map(|_| Vec::new()))
            .flatten();
        return (String::new(), empty_times);
    }
    match cfg.mode {
        DisfluencyMode::Conservative => (strip_fillers_conservative(text), None),
        DisfluencyMode::Enhanced => clean_enhanced_tracked(text, times, cfg, true),
    }
}

/// 迭代最多 4 轮至不动点，确保规则组合后幂等且无残留分隔符；复用 `units`、`deleted` 与 `strong_mask` 缓冲。
fn clean_enhanced_tracked(
    text: &str,
    times: Option<&[Option<CharTime>]>,
    cfg: &DisfluencyConfig,
    return_times: bool,
) -> (String, Option<Vec<Option<CharTime>>>) {
    let lex = lexicon::lexicon();
    let mut state = TrackedText::new(text, times);
    let mut deleted: Vec<bool> = vec![false; state.chars.len()];
    let mut strong_mask: Vec<bool> = vec![false; state.chars.len()];
    let mut units: Vec<Unit> = Vec::with_capacity(state.chars.len());
    let mut units_valid = false;
    let mut ever_changed = false;

    for _ in 0..4 {
        let mut changed = false;

        if pass_strip_fillers(&mut state, &mut deleted) {
            changed = true;
            units_valid = false;
        }

        if !units_valid {
            build_units_into(&state, &mut units);
            lex.mark_strong_char_mask(&state.chars, &mut strong_mask);
            units_valid = true;
        }
        if pass_collapse_stutters(&mut state, &units, &strong_mask, lex, &mut deleted, cfg) {
            changed = true;
            units_valid = false;
        }

        if !units_valid {
            build_units_into(&state, &mut units);
            lex.mark_strong_char_mask(&state.chars, &mut strong_mask);
            units_valid = true;
        }
        if pass_collapse_long_repeats(&mut state, &units, &mut deleted, cfg) {
            changed = true;
            units_valid = false;
        }

        if !units_valid {
            build_units_into(&state, &mut units);
            units_valid = true;
        }
        if pass_collapse_restarts(&mut state, &units, &mut deleted, cfg) {
            changed = true;
            units_valid = false;
        }

        if pass_cleanup_punct_and_spaces(&mut state, &mut deleted) {
            changed = true;
            units_valid = false;
        }

        if !changed {
            break;
        }
        ever_changed = true;
    }

    if !ever_changed {
        let out_times = return_times.then_some(state.times).flatten();
        return (text.to_string(), out_times);
    }
    let out_times = return_times.then_some(state.times).flatten();
    let out_text: String = state.chars.into_iter().collect();
    if let Some(ref ts) = out_times {
        debug_assert_eq!(ts.len(), out_text.chars().count());
    }
    (out_text, out_times)
}

/// 携带可选逐字时间与「此处前方刚被摘除过犹豫词」标记的字符缓冲。
struct TrackedText {
    chars: Vec<char>,
    times: Option<Vec<Option<CharTime>>>,
    filler_before: Vec<bool>,
}

impl TrackedText {
    fn new(text: &str, times: Option<&[Option<CharTime>]>) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        let times = times.filter(|t| t.len() == n).map(|t| t.to_vec());
        Self {
            chars,
            times,
            filler_before: vec![false; n],
        }
    }

    fn apply_deletions(
        &mut self,
        deleted: &[bool],
        any_del: bool,
        mark_filler_after: bool,
    ) -> bool {
        if !any_del {
            return false;
        }
        let n = self.chars.len();
        let mut write = 0usize;
        let mut pending_filler = false;

        for read in 0..n {
            if deleted[read] {
                if mark_filler_after || self.filler_before[read] {
                    pending_filler = true;
                }
                continue;
            }
            if write != read {
                self.chars[write] = self.chars[read];
                if let Some(ref mut ts) = self.times {
                    ts[write] = ts[read];
                }
            }
            self.filler_before[write] = self.filler_before[read] || pending_filler;
            pending_filler = false;
            write += 1;
        }

        self.chars.truncate(write);
        if let Some(ref mut ts) = self.times {
            ts.truncate(write);
        }
        self.filler_before.truncate(write);
        true
    }

    fn gap_ms(&self, prev_end_excl: usize, next_start: usize) -> Option<f32> {
        let times = self.times.as_ref()?;
        if prev_end_excl == 0 || next_start >= times.len() {
            return None;
        }
        let prev_t = (0..prev_end_excl).rev().find_map(|idx| times[idx])?;
        let next_t = times[next_start]?;
        Some((next_t.begin - prev_t.end).max(0.0) * 1000.0)
    }

    fn dur_ms(&self, start: usize, end_excl: usize) -> Option<f32> {
        let times = self.times.as_ref()?;
        if start >= end_excl || end_excl > times.len() {
            return None;
        }
        let first = (start..end_excl).find_map(|idx| times[idx])?;
        let last = (start..end_excl).rev().find_map(|idx| times[idx])?;
        Some((last.end - first.begin).max(0.0) * 1000.0)
    }

    fn any_filler_between(&self, from_idx: usize, to_idx_excl: usize) -> bool {
        let end = to_idx_excl.min(self.filler_before.len());
        let start = from_idx.min(end);
        self.filler_before[start..end].iter().any(|&b| b)
    }
}

#[inline]
fn reset_deleted(deleted: &mut Vec<bool>, n: usize) {
    if deleted.len() < n {
        deleted.resize(n, false);
    } else {
        deleted.truncate(n);
    }
    deleted.fill(false);
}

// ============================================================
// 词表与字符分类（首字分派 + match 分支避免线性扫描）
// ============================================================

/// 中文 T1 纯犹豫音：几乎不作正常实义词，句首/句中/句尾均可在无边界下摘除。
const FILLER_ZH_T1: &[&str] = &["呃啊", "嗯哼", "呃", "嗯"];

/// 中文 T2 边界受控犹豫词：必须具备边界/双侧隔离才摘，防止误伤 `额外`/`额度`/`额头`/`唉声叹气`/`呐喊`。
const FILLER_ZH_T2: &[&str] = &["额", "啊", "哦", "噢", "唉", "诶", "欸", "呐", "唔", "嘶"];

/// 中文多字填充语：仅句首或双侧标点/空白隔离时摘除（保留实义用法如 `我的意思就是说…`）。
const FILLER_ZH_ISOLATED_MULTI: &[&str] = &["那个啥", "怎么说呢", "咋说呢", "就是说"];

/// 英文纯犹豫音（允许句中双侧词边界直接摘除，不影响 `Uhura`）。
const FILLER_EN_PURE: &[&str] = &["hmm", "erm", "um", "uh"];

/// 英文边界受控犹豫音（仅句首/隔离/带分隔句尾摘除）。
const FILLER_EN_BOUNDARY: &[&str] = &["er", "mm", "ah", "eh"];

const FILLER_JA: &[&str] = &[
    "えーと",
    "えっと",
    "ええと",
    "うーん",
    "あのー",
    "あのう",
    "まあ",
];
const FILLER_KO: &[&str] = &["어", "음", "에", "아"];

/// 句尾带分隔（`，/、/空白`）时允许摘除的中文 T2 纯犹豫词；刻意不含 `啊/吧/呀/呢/啦/嘛/哦/噢`。
#[inline]
fn is_zh_trailing_with_sep(tok: &str) -> bool {
    matches!(tok, "呃啊" | "嗯哼" | "呃" | "嗯" | "额" | "唔")
}

/// 受保护的单字重复（拟声、笑声、应答、语气词、亲属称谓、常用 AA 叠词），≥3 连亦不折。
#[inline]
fn is_protected_single_repeat_zh(c: char) -> bool {
    matches!(
        c,
        '哈' | '嘿'
            | '呵'
            | '嘻'
            | '呜'
            | '哇'
            | '啪'
            | '咚'
            | '滴'
            | '咔'
            | '喵'
            | '汪'
            | '对'
            | '好'
            | '行'
            | '是'
            | '嗯'
            | '哦'
            | '噢'
            | '啊'
            | '哎'
            | '谢'
            | '爸'
            | '妈'
            | '哥'
            | '姐'
            | '弟'
            | '妹'
            | '爷'
            | '奶'
            | '叔'
            | '姨'
            | '刚'
            | '常'
            | '慢'
            | '天'
            | '年'
            | '人'
            | '个'
            | '看'
            | '想'
            | '试'
            | '说'
            | '走'
            | '听'
            | '问'
            | '聊'
            | '尝'
            | '坐'
            | '站'
            | '等'
            | '歇'
            | '停'
    )
}

/// 无条件可折叠的中文/日文 2–4 字话语标记 / 句首启始词重复（零分配匹配）。
#[inline]
fn is_repeat_cjk_unconditional(chars: &[char], start: usize, len: usize) -> bool {
    match len {
        2 => matches!(
            (chars[start], chars[start + 1]),
            ('然', '后')
                | ('就', '是')
                | ('那', '个')
                | ('这', '个')
                | ('所', '以')
                | ('反', '正')
                | ('其', '实')
                | ('我', '们')
                | ('你', '们')
                | ('他', '们')
                | ('咱', '们')
                | ('我', '想')
                | ('我', '要')
                | ('因', '为')
                | ('如', '果')
                | ('但', '是')
                | ('不', '过')
                | ('应', '该')
                | ('需', '要')
                | ('大', '概')
                | ('そ', 'の')
                | ('あ', 'の')
                | ('え', 'ー')
                | ('ま', 'あ')
        ),
        3 => matches!(
            (chars[start], chars[start + 1], chars[start + 2]),
            ('就', '是', '说')
                | ('主', '要', '是')
                | ('其', '实', '是')
                | ('我', '觉', '得')
                | ('我', '认', '为')
                | ('基', '本', '上')
                | ('な', 'ん', 'か')
        ),
        4 => matches!(
            (
                chars[start],
                chars[start + 1],
                chars[start + 2],
                chars[start + 3]
            ),
            ('ち', 'ょ', 'っ', 'と')
        ),
        _ => false,
    }
}

/// 受保护的中文 ABAB 动词重叠词（仅无停顿/无口水词桥接时保护；如有明显停顿/桥接仍可判为结巴）。
#[inline]
fn is_protected_abab_zh(chars: &[char], start: usize, len: usize) -> bool {
    if len != 2 {
        return false;
    }
    matches!(
        (chars[start], chars[start + 1]),
        ('研', '究')
            | ('讨', '论')
            | ('商', '量')
            | ('休', '息')
            | ('考', '虑')
            | ('打', '扫')
            | ('收', '拾')
            | ('检', '查')
            | ('核', '对')
            | ('确', '认')
            | ('沟', '通')
            | ('交', '流')
            | ('体', '验')
            | ('感', '受')
            | ('观', '察')
            | ('学', '习')
            | ('练', '习')
            | ('活', '动')
            | ('放', '松')
            | ('冷', '静')
            | ('分', '析')
            | ('整', '理')
            | ('复', '习')
            | ('预', '习')
            | ('锻', '炼')
            | ('庆', '祝')
            | ('准', '备')
            | ('介', '绍')
            | ('了', '解')
            | ('安', '排')
            | ('咨', '询')
            | ('比', '较')
            | ('参', '考')
            | ('试', '探')
            | ('打', '听')
            | ('核', '实')
            | ('核', '查')
            | ('协', '调')
            | ('尝', '尝')
            | ('琢', '磨')
            | ('排', '查')
            | ('复', '核')
            | ('测', '试')
            | ('验', '证')
    )
}

#[inline]
fn eq_ascii_slice_ci(chars: &[char], start: usize, end: usize, lit: &str) -> bool {
    let b = lit.as_bytes();
    end - start == b.len()
        && chars[start..end]
            .iter()
            .zip(b.iter())
            .all(|(&c, &lb)| c.is_ascii() && (c as u8).to_ascii_lowercase() == lb)
}

#[inline]
fn is_repeat_en_unconditional(chars: &[char], start: usize, end: usize) -> bool {
    const LIST: &[&str] = &[
        "i", "the", "a", "an", "and", "but", "like", "you", "we", "it", "to", "in", "of", "on",
        "is", "are", "was", "for", "with", "my", "our", "they", "he", "she", "this",
    ];
    match end - start {
        1 => eq_ascii_slice_ci(chars, start, end, "i") || eq_ascii_slice_ci(chars, start, end, "a"),
        2..=4 => LIST
            .iter()
            .any(|&w| eq_ascii_slice_ci(chars, start, end, w)),
        _ => false,
    }
}

#[inline]
fn is_en_starter(chars: &[char], start: usize, end: usize) -> bool {
    const STARTERS: &[&str] = &[
        "i", "we", "you", "they", "he", "she", "it", "there", "that", "this", "so", "but", "and",
        "well",
    ];
    end - start <= 5
        && STARTERS
            .iter()
            .any(|&w| eq_ascii_slice_ci(chars, start, end, w))
}

#[inline]
fn is_repeat_ko_unconditional(chars: &[char], start: usize, end: usize) -> bool {
    end - start == 1 && matches!(chars[start], '그' | '저' | '음' | '어' | '막' | '좀')
}

#[inline]
fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

#[inline]
fn is_han_char(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

#[inline]
fn is_kana_letter(c: char) -> bool {
    // 排除中点 '・'(0x30FB) 与长音符 'ー'(0x30FC)，避免把日文省略/拖音误折
    matches!(c as u32, 0x3041..=0x3096 | 0x30A1..=0x30FA)
}

#[inline]
fn is_hangul_char(c: char) -> bool {
    matches!(c as u32, 0xAC00..=0xD7AF | 0x1100..=0x11FF)
}

#[inline]
fn is_sentence_end(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | '；' | ';')
}

#[inline]
fn is_clause_sep(c: char) -> bool {
    matches!(c, '，' | ',' | '、')
}

#[inline]
fn is_any_punct_sep(c: char) -> bool {
    is_sentence_end(c) || is_clause_sep(c) || matches!(c, '：' | ':')
}

#[inline]
fn is_filler_boundary(c: char) -> bool {
    c.is_whitespace() || is_any_punct_sep(c)
}

#[inline]
fn is_cn_numeral_char(c: char) -> bool {
    matches!(
        c,
        '零' | '〇'
            | '一'
            | '二'
            | '两'
            | '三'
            | '四'
            | '五'
            | '六'
            | '七'
            | '八'
            | '九'
            | '十'
            | '百'
            | '千'
            | '万'
            | '亿'
            | '点'
            | '半'
    )
}

#[inline]
fn char_pinyin_plain(c: char) -> Option<&'static str> {
    if !is_han_char(c) {
        return None;
    }
    c.to_pinyin().map(|p| p.plain())
}

#[inline]
fn starts_with_exact(chars: &[char], k: usize, tok: &str) -> Option<usize> {
    let mut len = 0usize;
    for tc in tok.chars() {
        if k + len >= chars.len() || chars[k + len] != tc {
            return None;
        }
        len += 1;
    }
    Some(len)
}

#[inline]
fn starts_with_ascii_ci(chars: &[char], k: usize, tok: &str) -> Option<usize> {
    let b = tok.as_bytes();
    if k + b.len() > chars.len() {
        return None;
    }
    for (idx, &tb) in b.iter().enumerate() {
        if !chars[k + idx].eq_ignore_ascii_case(&(tb as char)) {
            return None;
        }
    }
    Some(b.len())
}

#[derive(Clone, Copy, Debug)]
struct FillerHit {
    len: usize,
    needs_after_boundary: bool,
    needs_before_boundary: bool,
    is_inline_pure: bool,
    is_trailing_with_sep: bool,
    is_trailing_bare: bool,
}

#[inline]
fn may_start_filler(c: char) -> bool {
    if c.is_ascii() {
        return matches!(c.to_ascii_lowercase(), 'h' | 'e' | 'u' | 'm' | 'a');
    }
    matches!(
        c,
        '呃' | '嗯'
            | '额'
            | '啊'
            | '哦'
            | '噢'
            | '唉'
            | '诶'
            | '欸'
            | '呐'
            | '唔'
            | '嘶'
            | '那'
            | '怎'
            | '咋'
            | '就'
            | 'え'
            | 'う'
            | 'あ'
            | 'ま'
            | '어'
            | '음'
            | '에'
            | '아'
    )
}

fn match_filler_at(chars: &[char], k: usize) -> Option<FillerHit> {
    let c0 = chars[k];
    if !may_start_filler(c0) {
        return None;
    }
    let mut best: Option<FillerHit> = None;
    let mut consider = |hit: FillerHit| {
        if best.map_or(true, |b| hit.len > b.len) {
            best = Some(hit);
        }
    };
    if c0.is_ascii() {
        if k == 0 || !chars[k - 1].is_ascii_alphanumeric() {
            for &tok in FILLER_EN_PURE {
                if let Some(len) = starts_with_ascii_ci(chars, k, tok) {
                    consider(FillerHit {
                        len,
                        needs_after_boundary: true,
                        needs_before_boundary: true,
                        is_inline_pure: true,
                        is_trailing_with_sep: true,
                        is_trailing_bare: false,
                    });
                }
            }
            for &tok in FILLER_EN_BOUNDARY {
                if let Some(len) = starts_with_ascii_ci(chars, k, tok) {
                    consider(FillerHit {
                        len,
                        needs_after_boundary: true,
                        needs_before_boundary: true,
                        is_inline_pure: false,
                        is_trailing_with_sep: true,
                        is_trailing_bare: false,
                    });
                }
            }
        }
        return best;
    }
    for &tok in FILLER_ZH_T1 {
        if let Some(len) = starts_with_exact(chars, k, tok) {
            consider(FillerHit {
                len,
                needs_after_boundary: false,
                needs_before_boundary: false,
                is_inline_pure: true,
                is_trailing_with_sep: true,
                is_trailing_bare: true,
            });
        }
    }
    for &tok in FILLER_ZH_T2 {
        if let Some(len) = starts_with_exact(chars, k, tok) {
            let trail_sep = is_zh_trailing_with_sep(tok);
            consider(FillerHit {
                len,
                needs_after_boundary: true,
                needs_before_boundary: false,
                is_inline_pure: false,
                is_trailing_with_sep: trail_sep,
                is_trailing_bare: false,
            });
        }
    }
    for &tok in FILLER_ZH_ISOLATED_MULTI {
        if let Some(len) = starts_with_exact(chars, k, tok) {
            consider(FillerHit {
                len,
                needs_after_boundary: true,
                needs_before_boundary: true,
                is_inline_pure: false,
                is_trailing_with_sep: false,
                is_trailing_bare: false,
            });
        }
    }
    for &tok in FILLER_JA.iter().chain(FILLER_KO) {
        if let Some(len) = starts_with_exact(chars, k, tok) {
            consider(FillerHit {
                len,
                needs_after_boundary: true,
                needs_before_boundary: true,
                is_inline_pure: false,
                is_trailing_with_sep: false,
                is_trailing_bare: false,
            });
        }
    }
    best
}

#[inline]
fn boundary_after_ok(chars: &[char], end_excl: usize, en_word: bool) -> bool {
    if end_excl >= chars.len() {
        return true;
    }
    let c = chars[end_excl];
    if en_word {
        !c.is_ascii_alphanumeric()
    } else {
        is_filler_boundary(c)
    }
}

#[inline]
fn is_ascii_span(chars: &[char], start: usize, end_excl: usize) -> bool {
    start < end_excl
        && chars[start..end_excl]
            .iter()
            .all(|c| c.is_ascii_alphabetic())
}

// ============================================================
// Pass 1：句前 / 句中 / 句尾纯犹豫语气词摘除
// ============================================================

fn pass_strip_fillers(state: &mut TrackedText, deleted: &mut Vec<bool>) -> bool {
    let chars = &state.chars;
    let n = chars.len();
    reset_deleted(deleted, n);
    let mut any_del = false;
    let mut i = 0usize;
    let mut at_sentence_start = true;
    let mut after_clause_sep = false;

    while i < n {
        if deleted[i] {
            i += 1;
            continue;
        }
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }

        // 1) 句首位置：贪婪摘除犹豫词链 + 其后紧邻分隔符
        if at_sentence_start {
            let mut cur = i;
            let mut matched = false;
            let mut strict = false;
            let mut last_en = false;
            while cur < n {
                if let Some(hit) = match_filler_at(chars, cur) {
                    last_en = is_ascii_span(chars, cur, cur + hit.len);
                    strict |= hit.needs_after_boundary;
                    cur += hit.len;
                    matched = true;
                } else {
                    break;
                }
            }
            if matched && (!strict || boundary_after_ok(chars, cur, last_en)) {
                for d in &mut deleted[i..cur] {
                    *d = true;
                }
                any_del |= cur > i;
                let mut trail = cur;
                while trail < n && (chars[trail].is_whitespace() || is_clause_sep(chars[trail])) {
                    deleted[trail] = true;
                    any_del = true;
                    trail += 1;
                }
                i = trail;
                continue;
            }
        }

        // 2) 逗号/顿号之后（句中分句开头）：摘除隔离犹豫词或 T1 纯犹豫音
        if after_clause_sep {
            if let Some(hit) = match_filler_at(chars, i) {
                let end = i + hit.len;
                let en = is_ascii_span(chars, i, end);
                let mut look = end;
                while look < n && chars[look].is_whitespace() {
                    look += 1;
                }
                let isolated_end =
                    look >= n || is_sentence_end(chars[look]) || is_clause_sep(chars[look]);
                let inline_ok = hit.is_inline_pure
                    && (!hit.needs_after_boundary || boundary_after_ok(chars, end, en));
                let trailing_ok =
                    hit.is_trailing_with_sep && (look >= n || is_sentence_end(chars[look]));
                if isolated_end || inline_ok || trailing_ok {
                    if look >= n || is_sentence_end(chars[look]) {
                        let mut prev = i;
                        while prev > 0 && chars[prev - 1].is_whitespace() {
                            deleted[prev - 1] = true;
                            any_del = true;
                            prev -= 1;
                        }
                        if prev > 0 && is_clause_sep(chars[prev - 1]) {
                            deleted[prev - 1] = true;
                            any_del = true;
                        }
                    }
                    for d in &mut deleted[i..end] {
                        *d = true;
                    }
                    any_del |= end > i;
                    let mut trail = end;
                    if isolated_end && look < n && is_clause_sep(chars[look]) {
                        trail = look + 1;
                        while trail < n && chars[trail].is_whitespace() {
                            trail += 1;
                        }
                        if en && hit.is_inline_pure {
                            let mut prev = i;
                            while prev > 0 && chars[prev - 1].is_whitespace() {
                                deleted[prev - 1] = true;
                                any_del = true;
                                prev -= 1;
                            }
                            if prev > 0 && is_clause_sep(chars[prev - 1]) {
                                deleted[prev - 1] = true;
                                any_del = true;
                            }
                            if trail > end
                                && trail < n
                                && chars[trail].is_ascii_alphanumeric()
                                && chars[trail - 1].is_whitespace()
                            {
                                trail -= 1;
                            }
                        }
                    } else if inline_ok {
                        while trail < n && chars[trail].is_whitespace() {
                            trail += 1;
                        }
                    }
                    for d in &mut deleted[end..trail] {
                        *d = true;
                    }
                    any_del |= trail > end;
                    i = trail;
                    after_clause_sep = !isolated_end || (look < n && is_clause_sep(chars[look]));
                    continue;
                }
            }
        }

        // 3) 句中内联纯犹豫词（无逗号隔开）：`今天嗯天气不错` / `我觉得呃这个` / `I um think`
        if let Some(hit) = match_filler_at(chars, i) {
            let end = i + hit.len;
            let en = is_ascii_span(chars, i, end);
            if hit.is_inline_pure {
                let before_ok =
                    !hit.needs_before_boundary || i == 0 || !chars[i - 1].is_ascii_alphanumeric();
                let after_ok = !hit.needs_after_boundary || boundary_after_ok(chars, end, en);
                if before_ok && after_ok {
                    let mut look = end;
                    while look < n && chars[look].is_whitespace() {
                        look += 1;
                    }
                    let at_end = look >= n || is_sentence_end(chars[look]);
                    if !at_end || hit.is_trailing_bare || hit.is_trailing_with_sep {
                        let mut del_start = i;
                        if en && i > 0 && chars[i - 1].is_whitespace() {
                            let mut prev = i;
                            while prev > 0 && chars[prev - 1].is_whitespace() {
                                prev -= 1;
                            }
                            if at_end || (look < n && chars[look].is_whitespace()) {
                                del_start = prev;
                            }
                        } else if at_end && hit.is_trailing_with_sep && !hit.is_trailing_bare {
                            let mut prev = i;
                            while prev > 0 && chars[prev - 1].is_whitespace() {
                                prev -= 1;
                            }
                            if prev > 0 && is_clause_sep(chars[prev - 1]) {
                                prev -= 1;
                            }
                            del_start = prev;
                        }
                        for d in &mut deleted[del_start..end] {
                            *d = true;
                        }
                        any_del |= end > del_start;
                        i = end;
                        continue;
                    }
                }
            } else if hit.is_trailing_with_sep && i > 0 {
                let mut prev = i;
                while prev > 0 && chars[prev - 1].is_whitespace() {
                    prev -= 1;
                }
                let had_sep = prev < i;
                let mut look = end;
                while look < n && chars[look].is_whitespace() {
                    look += 1;
                }
                let at_end = look >= n || is_sentence_end(chars[look]);
                if had_sep
                    && at_end
                    && (!hit.needs_after_boundary || boundary_after_ok(chars, end, en))
                {
                    for d in &mut deleted[prev..end] {
                        *d = true;
                    }
                    any_del |= end > prev;
                    i = end;
                    continue;
                }
            }
        }

        at_sentence_start = is_sentence_end(c);
        after_clause_sep = is_clause_sep(c);
        i += 1;
    }

    state.apply_deletions(deleted, any_del, true)
}

// ============================================================
// 零堆分配逻辑单元视图（供 Pass 3 / 4a / 4b 复用）
// ============================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitKind {
    Cjk(char),
    Symbol(char),
    Ascii,
    Hangul,
}

#[derive(Clone, Copy, Debug)]
struct Unit {
    kind: UnitKind,
    start: usize,
    end: usize,
    sep_has_comma: bool,
    crossed_sentence_end: bool,
    crossed_filler: bool,
}

impl Unit {
    #[inline]
    fn is_cjk(&self) -> bool {
        matches!(self.kind, UnitKind::Cjk(_))
    }

    #[inline]
    fn char_len(&self) -> usize {
        self.end - self.start
    }
}

fn build_units_into(state: &TrackedText, units: &mut Vec<Unit>) {
    units.clear();
    let chars = &state.chars;
    let n = chars.len();
    let mut i = 0usize;
    let mut sep_comma = false;
    let mut sep_sent = false;
    let mut sep_filler = false;

    while i < n {
        let c = chars[i];
        sep_filler |= state.filler_before[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if is_sentence_end(c) {
            sep_sent = true;
            i += 1;
            continue;
        }
        if is_clause_sep(c) || matches!(c, '：' | ':') {
            sep_comma = true;
            i += 1;
            continue;
        }
        if c.is_ascii_alphanumeric() {
            let start = i;
            while i < n && chars[i].is_ascii_alphanumeric() {
                if i > start {
                    sep_filler |= state.filler_before[i];
                }
                i += 1;
            }
            units.push(Unit {
                kind: UnitKind::Ascii,
                start,
                end: i,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
        } else if is_hangul_char(c) {
            let start = i;
            while i < n && is_hangul_char(chars[i]) {
                if i > start {
                    sep_filler |= state.filler_before[i];
                }
                i += 1;
            }
            units.push(Unit {
                kind: UnitKind::Hangul,
                start,
                end: i,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
        } else if is_cjk_char(c) {
            units.push(Unit {
                kind: UnitKind::Cjk(c),
                start: i,
                end: i + 1,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
            i += 1;
        } else {
            units.push(Unit {
                kind: UnitKind::Symbol(c),
                start: i,
                end: i + 1,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
            i += 1;
        }
        sep_comma = false;
        sep_sent = false;
        sep_filler = false;
    }
}

#[inline]
fn unit_eq(chars: &[char], a: &Unit, b: &Unit) -> bool {
    match (a.kind, b.kind) {
        (UnitKind::Cjk(ca), UnitKind::Cjk(cb)) | (UnitKind::Symbol(ca), UnitKind::Symbol(cb)) => {
            ca == cb
        }
        (UnitKind::Ascii, UnitKind::Ascii) => {
            a.end - a.start == b.end - b.start
                && chars[a.start..a.end]
                    .iter()
                    .zip(&chars[b.start..b.end])
                    .all(|(x, y)| x.eq_ignore_ascii_case(y))
        }
        (UnitKind::Hangul, UnitKind::Hangul) => chars[a.start..a.end] == chars[b.start..b.end],
        _ => false,
    }
}

#[inline]
fn has_pause_or_prolong(
    state: &TrackedText,
    prev: &Unit,
    next: &Unit,
    cfg: &DisfluencyConfig,
) -> bool {
    if state.times.is_none() {
        return false;
    }
    if let Some(gap) = state.gap_ms(prev.end, next.start) {
        if gap >= cfg.stutter_gap_ms {
            return true;
        }
    }
    if let Some(dur) = state.dur_ms(prev.start, prev.end) {
        let len = (prev.end - prev.start).max(1) as f32;
        if dur >= cfg.prolong_char_ms * len {
            return true;
        }
    }
    false
}

#[inline]
fn units_match(chars: &[char], a: &[Unit], b: &[Unit]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| unit_eq(chars, x, y))
}

#[inline]
fn is_cjk_run(units: &[Unit]) -> bool {
    !units.is_empty() && units.iter().all(|u| u.is_cjk())
}

fn is_periodic_units(chars: &[char], units: &[Unit]) -> bool {
    let l = units.len();
    if l <= 1 {
        return false;
    }
    (1..=l / 2).any(|p| l % p == 0 && (p..l).all(|i| unit_eq(chars, &units[i], &units[i % p])))
}

#[inline]
fn has_letters(chars: &[char], units: &[Unit]) -> bool {
    units.iter().any(|u| match u.kind {
        UnitKind::Cjk(_) | UnitKind::Hangul => true,
        UnitKind::Ascii => chars[u.start..u.end].iter().any(|c| c.is_alphabetic()),
        UnitKind::Symbol(c) => c.is_alphabetic(),
    })
}

#[inline]
fn is_all_cn_numerals(units: &[Unit]) -> bool {
    !units.is_empty()
        && units.iter().all(
            |u| matches!(u.kind, UnitKind::Cjk(c) | UnitKind::Symbol(c) if is_cn_numeral_char(c)),
        )
}

#[inline]
fn has_internal_sentence_end(units: &[Unit], start: usize, end_excl: usize) -> bool {
    (start + 1..end_excl).any(|k| units[k].crossed_sentence_end)
}

// ============================================================
// Pass 3：分层结巴折叠（中/日/韩/英词表保护 + 未保护单字 2 连叠折叠）
// ============================================================

fn pass_collapse_stutters(
    state: &mut TrackedText,
    units: &[Unit],
    strong_mask: &[bool],
    lex: &lexicon::CompiledLexicon,
    deleted: &mut Vec<bool>,
    cfg: &DisfluencyConfig,
) -> bool {
    let m = units.len();
    if m < 2 {
        return false;
    }
    let chars = &state.chars;
    reset_deleted(deleted, chars.len());
    let mut any_del = false;
    let mut i = 0usize;

    while i < m {
        let u = &units[i];
        // A) 非 CJK 词（英文 / 韩文）重复（先懒判相邻相等，避免对非重复词查词表）
        if !u.is_cjk() {
            let is_en = u.kind == UnitKind::Ascii
                && chars[u.start..u.end]
                    .iter()
                    .all(|c| c.is_ascii_alphabetic());
            let is_ko = u.kind == UnitKind::Hangul;
            if (is_en || is_ko) && i + 1 < m {
                let next0 = &units[i + 1];
                if !next0.crossed_sentence_end && unit_eq(chars, next0, u) {
                    if is_en && lex.is_en_double_strong(chars, u.start, u.end) {
                        i += 1;
                        continue;
                    }
                    if is_ko
                        && ((strong_mask[u.start] && strong_mask[next0.start])
                            || lex.is_ko_strong_pair(chars, u.start, u.end, next0.start, next0.end))
                    {
                        i += 1;
                        continue;
                    }
                    let is_en_weak = is_en && lex.is_en_double_weak(chars, u.start, u.end);
                    let unconditional = if is_en {
                        !is_en_weak && is_repeat_en_unconditional(chars, u.start, u.end)
                    } else {
                        is_repeat_ko_unconditional(chars, u.start, u.end)
                    };
                    let mut cnt = 1usize;
                    let mut last = i;
                    while last + 1 < m {
                        let next = &units[last + 1];
                        if next.crossed_sentence_end || !unit_eq(chars, next, u) {
                            break;
                        }
                        let has_filler = next.crossed_filler
                            || state.any_filler_between(units[last].end, next.start + 1);
                        let has_pause = has_pause_or_prolong(state, &units[last], next, cfg);
                        let allowed = if is_en_weak {
                            next.sep_has_comma || has_filler || has_pause
                        } else {
                            unconditional || has_filler || has_pause
                        };
                        if allowed {
                            cnt += 1;
                            last += 1;
                        } else {
                            break;
                        }
                    }
                    if cnt >= 2 {
                        for d in &mut deleted[u.end..units[last].end] {
                            *d = true;
                        }
                        any_del = true;
                        i = last + 1;
                        continue;
                    }
                }
            }
            i += 1;
            continue;
        }

        // B) 中文/日文 2–4 字短词紧邻/逗号/口水词桥接/停顿重复（长于单字优先匹配）
        let mut folded_multi = false;
        for p in (2..=4usize).rev() {
            if i + 2 * p > m {
                continue;
            }
            if !unit_eq(chars, &units[i], &units[i + p]) {
                continue;
            }
            if !is_cjk_run(&units[i..i + p]) || !is_cjk_run(&units[i + p..i + 2 * p]) {
                continue;
            }
            if has_internal_sentence_end(units, i, i + p)
                || units[i + p].crossed_sentence_end
                || has_internal_sentence_end(units, i + p, i + 2 * p)
            {
                continue;
            }
            if !units_match(chars, &units[i..i + p], &units[i + p..i + 2 * p]) {
                continue;
            }
            if is_periodic_units(chars, &units[i..i + p]) {
                continue;
            }
            // 日/中强保护拟声拟态或固有叠词（如 キラキラ / ドキドキ）：恒不折叠
            if units[i..i + 2 * p].iter().all(|uu| strong_mask[uu.start]) {
                continue;
            }
            let unconditional = is_repeat_cjk_unconditional(chars, u.start, p);
            let adjacent_ab = p == 2 && units[i + 1].start == u.start + 1;
            let protected_abab = is_protected_abab_zh(chars, u.start, p)
                || (adjacent_ab && lex.is_zh_abab_weak(chars, u.start, 2));

            let next_head = &units[i + p];
            let prev_tail = &units[i + p - 1];
            let has_filler_bridge = next_head.crossed_filler
                || state.any_filler_between(prev_tail.end, next_head.start + 1);
            let has_pause = has_pause_or_prolong(state, prev_tail, next_head, cfg);

            let allowed = if protected_abab {
                has_filler_bridge || has_pause
            } else {
                unconditional || has_filler_bridge || has_pause
            };
            if !allowed {
                continue;
            }
            let mut cnt = 2usize;
            while i + (cnt + 1) * p <= m {
                let b0 = i + cnt * p;
                if units[b0].crossed_sentence_end
                    || has_internal_sentence_end(units, b0, b0 + p)
                    || !units_match(chars, &units[i..i + p], &units[b0..b0 + p])
                {
                    break;
                }
                cnt += 1;
            }
            let del_from = units[i + p - 1].end;
            let del_to = units[i + cnt * p - 1].end;
            for d in &mut deleted[del_from..del_to] {
                *d = true;
            }
            any_del = true;
            i += cnt * p;
            folded_multi = true;
            break;
        }
        if folded_multi {
            continue;
        }

        // C) 中文/日文单字结巴：
        //    - 受保护单字、数字或命中 strong_mask（如 金灿灿/慢吞吞/おお/いい/ここ）绝不折叠；
        //    - 其余单字连续 ≥2 次（含无停顿 2 连叠）折叠为 1 个。
        let ch = match u.kind {
            UnitKind::Cjk(c) if is_han_char(c) || is_kana_letter(c) => c,
            _ => {
                i += 1;
                continue;
            }
        };
        if is_protected_single_repeat_zh(ch) || is_cn_numeral_char(ch) {
            i += 1;
            continue;
        }
        let mut cnt = 1usize;
        let mut last = i;
        while last + 1 < m {
            let next = &units[last + 1];
            if next.crossed_sentence_end || next.kind != UnitKind::Cjk(ch) {
                break;
            }
            cnt += 1;
            last += 1;
        }
        if cnt >= 2 {
            if strong_mask[u.start] && strong_mask[units[i + 1].start] {
                i += 1;
                continue;
            }
            for d in &mut deleted[u.end..units[last].end] {
                *d = true;
            }
            any_del = true;
            i = last + 1;
            continue;
        }
        i += 1;
    }

    state.apply_deletions(deleted, any_del, false)
}

// ============================================================
// Pass 4a：整段一字不差重复折叠（扩展：中文 ≥5 字；英文 ≥2 词需桥接/逗号/停顿或 ≥3 词）
// ============================================================

fn pass_collapse_long_repeats(
    state: &mut TrackedText,
    units: &[Unit],
    deleted: &mut Vec<bool>,
    cfg: &DisfluencyConfig,
) -> bool {
    let m = units.len();
    if m < 2 {
        return false;
    }
    let chars = &state.chars;
    reset_deleted(deleted, chars.len());
    let mut any_del = false;
    let mut t = 0usize;

    while t < m {
        let max_l = (m - t) / 2;
        let mut chosen = 0usize;
        for l in (1..=max_l).rev() {
            // 先比首单元，99% 非重复直接跳过
            if !unit_eq(chars, &units[t], &units[t + l]) {
                continue;
            }
            if !units_match(chars, &units[t..t + l], &units[t + l..t + 2 * l]) {
                continue;
            }
            let seg = &units[t..t + l];
            if !has_letters(chars, seg) || is_periodic_units(chars, seg) {
                continue;
            }
            let has_cjk = seg.iter().any(|u| u.is_cjk());
            let foldable = if has_cjk {
                let char_len: usize = seg.iter().map(|u| u.char_len()).sum();
                char_len >= 5
            } else if l >= 3 {
                true
            } else if l == 2 {
                let next_head = &units[t + l];
                let prev_tail = &units[t + l - 1];
                is_en_starter(chars, seg[0].start, seg[0].end)
                    || next_head.sep_has_comma
                    || next_head.crossed_filler
                    || has_pause_or_prolong(state, prev_tail, next_head, cfg)
            } else {
                false
            };
            if foldable {
                chosen = l;
                break;
            }
        }
        if chosen == 0 {
            t += 1;
            continue;
        }
        let mut cnt = 1usize;
        while t + (cnt + 1) * chosen <= m
            && units_match(
                chars,
                &units[t..t + chosen],
                &units[t + cnt * chosen..t + (cnt + 1) * chosen],
            )
        {
            cnt += 1;
        }
        let del_from = units[t + chosen - 1].end;
        let del_to = units[t + cnt * chosen - 1].end;
        for d in &mut deleted[del_from..del_to] {
            *d = true;
        }
        any_del = true;
        t += cnt * chosen;
    }

    state.apply_deletions(deleted, any_del, false)
}

// ============================================================
// Pass 4b：增强「说一半重说」（懒查末字拼音 + 首单元剪枝）
// ============================================================

fn prefix_matches(chars: &[char], prev: &[Unit], next: &[Unit], phonetic_ok: bool) -> bool {
    if next.len() <= prev.len() || prev.is_empty() {
        return false;
    }
    if !unit_eq(chars, &prev[0], &next[0]) {
        return false;
    }
    if units_match(chars, prev, &next[..prev.len()]) {
        return true;
    }
    if !phonetic_ok || prev.len() < 3 || !is_cjk_run(prev) || !is_cjk_run(&next[..prev.len()]) {
        return false;
    }
    if !units_match(chars, &prev[..prev.len() - 1], &next[..prev.len() - 1]) {
        return false;
    }
    // 仅在此刻懒查末字拼音（省掉全句 99%+ 拼音表查询）
    match (prev[prev.len() - 1].kind, next[prev.len() - 1].kind) {
        (UnitKind::Cjk(cp), UnitKind::Cjk(cn)) => {
            if cp == cn {
                true
            } else {
                matches!(
                    (char_pinyin_plain(cp), char_pinyin_plain(cn)),
                    (Some(a), Some(b)) if a == b
                )
            }
        }
        _ => false,
    }
}

fn pass_collapse_restarts(
    state: &mut TrackedText,
    units: &[Unit],
    deleted: &mut Vec<bool>,
    cfg: &DisfluencyConfig,
) -> bool {
    let m = units.len();
    if m < 3 {
        return false;
    }
    let chars = &state.chars;
    let mut segs: Vec<(usize, usize)> = Vec::new();
    let mut s = 0usize;
    for i in 1..m {
        if units[i].sep_has_comma || units[i].crossed_sentence_end {
            segs.push((s, i));
            s = i;
        }
    }
    segs.push((s, m));

    reset_deleted(deleted, chars.len());
    let mut any_del = false;

    // 1) 标点分隔的相邻段重说
    for k in 0..segs.len().saturating_sub(1) {
        let (p0, p1) = segs[k];
        let (n0, n1) = segs[k + 1];
        if p0 >= p1 || n0 >= n1 || units[n0].crossed_sentence_end {
            continue;
        }
        let prev = &units[p0..p1];
        let next = &units[n0..n1];
        // 首单元不等直接跳过（含精确重说与前 len-1 字相同的同音末字重说）
        if next.len() <= prev.len() || !unit_eq(chars, &prev[0], &next[0]) {
            continue;
        }
        let has_filler_bridge = units[n0].crossed_filler
            || state.any_filler_between(units[p1 - 1].end, units[n0].start + 1);
        let has_pause = has_pause_or_prolong(state, &units[p1 - 1], &units[n0], cfg);
        let has_cjk = prev.iter().any(|u| u.is_cjk());
        let len_ok = if has_cjk {
            let chars_len: usize = prev.iter().map(|u| u.char_len()).sum();
            chars_len >= 3 || (chars_len == 2 && (has_filler_bridge || has_pause))
        } else {
            prev.len() >= 2
        };
        if !len_ok {
            continue;
        }
        let phonetic_ok = cfg.phonetic_restart
            && (prev.len() >= 4 || (prev.len() >= 3 && (has_filler_bridge || has_pause)));
        if !prefix_matches(chars, prev, next, phonetic_ok) {
            continue;
        }
        if !has_letters(chars, prev) || is_periodic_units(chars, prev) || is_all_cn_numerals(prev) {
            continue;
        }
        for d in &mut deleted[units[p0].start..units[n0].start] {
            *d = true;
        }
        any_del = true;
    }

    // 2) 无逗号但有口水词桥接/明显停顿的段内重说（先判首单元与桥接/停顿，避免 O(m^4)）
    for &(seg_s, seg_e) in &segs {
        let mut i = seg_s;
        while i + 3 <= seg_e {
            let mut matched_len = 0usize;
            for l in (2..=(seg_e - i) / 2).rev() {
                let split = i + l;
                if units[split].crossed_sentence_end || !unit_eq(chars, &units[i], &units[split]) {
                    continue;
                }
                let has_filler_bridge = units[split].crossed_filler
                    || state.any_filler_between(units[split - 1].end, units[split].start + 1);
                let has_pause = has_pause_or_prolong(state, &units[split - 1], &units[split], cfg);
                if !(has_filler_bridge || has_pause) {
                    continue;
                }
                let prev = &units[i..split];
                let next = &units[split..seg_e];
                let phonetic_ok = cfg.phonetic_restart && prev.len() >= 3;
                if !prefix_matches(chars, prev, next, phonetic_ok) {
                    continue;
                }
                if !has_letters(chars, prev)
                    || is_periodic_units(chars, prev)
                    || is_all_cn_numerals(prev)
                {
                    continue;
                }
                matched_len = l;
                break;
            }
            if matched_len > 0 {
                for d in &mut deleted[units[i].start..units[i + matched_len].start] {
                    *d = true;
                }
                any_del = true;
                i += matched_len;
            } else {
                i += 1;
            }
        }
    }

    state.apply_deletions(deleted, any_del, false)
}

// ============================================================
// Pass 5：标点与空白收整
// ============================================================

fn pass_cleanup_punct_and_spaces(state: &mut TrackedText, deleted: &mut Vec<bool>) -> bool {
    let chars = &state.chars;
    let n = chars.len();
    reset_deleted(deleted, n);
    let mut any_del = false;

    let mut i = 0usize;
    while i < n && (chars[i].is_whitespace() || is_clause_sep(chars[i])) {
        deleted[i] = true;
        any_del = true;
        i += 1;
    }

    let mut prev_kept: Option<usize> = None;
    for idx in i..n {
        if deleted[idx] {
            continue;
        }
        let c = chars[idx];
        if let Some(p) = prev_kept {
            let pc = chars[p];
            if is_clause_sep(pc) && is_clause_sep(c) {
                deleted[idx] = true;
                any_del = true;
                continue;
            }
            if is_sentence_end(pc) && is_clause_sep(c) {
                deleted[idx] = true;
                any_del = true;
                continue;
            }
            if is_clause_sep(pc) && is_sentence_end(c) {
                deleted[p] = true;
                any_del = true;
            }
            if pc.is_whitespace() && c.is_whitespace() {
                deleted[idx] = true;
                any_del = true;
                continue;
            }
            if pc.is_whitespace() && (is_clause_sep(c) || is_sentence_end(c)) {
                deleted[p] = true;
                any_del = true;
            }
        }
        prev_kept = Some(idx);
    }

    let mut tail = n;
    while tail > 0 {
        let idx = tail - 1;
        if deleted[idx] {
            tail -= 1;
            continue;
        }
        if chars[idx].is_whitespace() || is_clause_sep(chars[idx]) {
            deleted[idx] = true;
            any_del = true;
            tail -= 1;
        } else {
            break;
        }
    }

    state.apply_deletions(deleted, any_del, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::char_times::{self, TsSource};

    fn ct(begin: f32, end: f32) -> Option<CharTime> {
        Some(CharTime {
            begin,
            end,
            src: TsSource::Aligned,
        })
    }

    fn enhanced(text: &str) -> String {
        clean_disfluencies(text, None, &DisfluencyConfig::from_enabled(true))
    }

    fn enhanced_timed(text: &str, times: &[Option<CharTime>]) -> String {
        clean_disfluencies(text, Some(times), &DisfluencyConfig::from_enabled(true))
    }

    #[test]
    fn conservative_mode_matches_existing_function() {
        let samples = [
            "呃，我觉得这个方案可以",
            "我觉得，呃，这个方案",
            "我我我觉得可以",
            "然后然后我们开始",
            "你们的支，你们的知识",
        ];
        let cfg = DisfluencyConfig::from_enabled(false);
        for s in samples {
            assert_eq!(
                clean_disfluencies(s, None, &cfg),
                strip_fillers_conservative(s),
                "conservative mode must stay identical: {s}"
            );
            let (_, ts) = clean_disfluencies_with_times(s, None, &cfg);
            assert!(ts.is_none());
        }
    }

    #[test]
    fn strips_leading_mid_and_trailing_fillers() {
        assert_eq!(enhanced("额，我觉得这个方案可以"), "我觉得这个方案可以");
        assert_eq!(enhanced("我觉得，呃，这个方案可以"), "我觉得，这个方案可以");
        assert_eq!(enhanced("我觉得，额，这个方案可以"), "我觉得，这个方案可以");
        assert_eq!(enhanced("今天嗯天气不错"), "今天天气不错");
        assert_eq!(enhanced("我觉得呃这个可行"), "我觉得这个可行");
        assert_eq!(enhanced("这个方案可以，呃。"), "这个方案可以。");
        assert_eq!(enhanced("明天见嗯。"), "明天见。");
        assert_eq!(enhanced("我们明天去，额"), "我们明天去");
        assert_eq!(enhanced("I, um, think so."), "I think so.");
        assert_eq!(enhanced("I um think so."), "I think so.");
        assert_eq!(enhanced("That sounds good, um."), "That sounds good.");
    }

    #[test]
    fn preserves_meaningful_e_and_modal_particles() {
        for s in [
            "额外费用需要报销",
            "额度不够了",
            "额头有点疼",
            "这个月余额。",
            "报销金额。",
            "剩余名额。",
            "好啊。",
            "走吧。",
            "对呀。",
            "行呢。",
            "快点啦！",
            "Uhura is a character.",
            "我的意思就是说他不来了",
        ] {
            assert_eq!(enhanced(s), s, "must preserve: {s}");
        }
    }

    #[test]
    fn folds_unprotected_double_repeats_and_protects_reduplication_lexicon() {
        for s in [
            "金灿灿",
            "傻兮兮",
            "笑嘻嘻",
            "静悄悄",
            "白茫茫",
            "黑漆漆",
            "慢吞吞",
            "看看",
            "想想",
            "试试",
        ] {
            assert_eq!(enhanced(s), s, "must protect reduplication: {s}");
        }
        assert_eq!(enhanced("我我觉得可以"), "我觉得可以");
        assert_eq!(enhanced("那那个方案"), "那个方案");
        assert_eq!(enhanced("这这个东西"), "这个东西");
    }

    #[test]
    fn folds_triple_single_stutter_and_protects_onomatopoeia_answers() {
        assert_eq!(enhanced("我我我觉得可以"), "我觉得可以");
        assert_eq!(enhanced("那那那个方案"), "那个方案");
        assert_eq!(enhanced("这这这个不错"), "这个不错");
        assert_eq!(enhanced("他他他说行"), "他说行");

        for s in ["哈哈哈太好笑了", "对对对对", "好好好", "是是是", "谢谢"] {
            assert_eq!(enhanced(s), s, "must protect: {s}");
        }
    }

    #[test]
    fn folds_single_double_repeat_and_keeps_strong_lexicon_under_mild_pause() {
        let text = "我我想去";
        let times = [ct(0.0, 0.1), ct(0.36, 0.46), ct(0.46, 0.56), ct(0.56, 0.66)];
        assert_eq!(enhanced_timed(text, &times), "我想去");

        let fast = [ct(0.0, 0.1), ct(0.14, 0.24), ct(0.24, 0.34), ct(0.34, 0.44)];
        assert_eq!(enhanced_timed(text, &fast), "我想去");

        let abb = "金灿灿";
        let abb_paused = [ct(0.0, 0.1), ct(0.12, 0.22), ct(0.45, 0.55)];
        assert_eq!(enhanced_timed(abb, &abb_paused), "金灿灿");

        assert_eq!(enhanced("我，呃，我觉得可以"), "我觉得可以");
        assert_eq!(enhanced("我，我想去"), "我想去");
    }

    #[test]
    fn pr_c_four_language_lexicon_and_double_fold() {
        // 中文：未保护 2 连叠折叠，词表内 ABB/AABB/AAB/AA/ABAB 保护
        assert_eq!(enhanced("他他不想来"), "他不想来");
        assert_eq!(enhanced("去去公司"), "去公司");
        assert_eq!(enhanced("在在家里"), "在家里");
        assert_eq!(enhanced("我我金灿灿的"), "我金灿灿的");
        assert_eq!(enhanced("金金灿灿"), "金灿灿");
        for s in [
            "高高兴兴",
            "毛茸茸",
            "亮晶晶",
            "缓缓",
            "渐渐",
            "偷偷",
            "悄悄",
            "某某",
        ] {
            assert_eq!(enhanced(s), s, "must protect ZH strong: {s}");
        }

        // 日文：拟声拟态与正常拼写长音保护
        for s in [
            "キラキラ",
            "ドキドキ",
            "わくわく",
            "いい",
            "ここ",
            "おおきい",
            "ええ",
        ] {
            assert_eq!(enhanced(s), s, "must protect JA strong: {s}");
        }
        assert_eq!(enhanced("そその案"), "その案");
        assert_eq!(enhanced("ててすと"), "てすと");
        assert_eq!(enhanced("あーっ"), "あーっ");

        // 韩文：固有拟声拟态保护（连写与空格拆分均保护）
        for s in [
            "반짝반짝",
            "두근두근",
            "멍멍",
            "반짝 반짝",
            "두근 두근",
            "멍 멍",
        ] {
            assert_eq!(enhanced(s), s, "must protect KO strong: {s}");
        }
        assert_eq!(enhanced("그 그거"), "그 그거");
        assert_eq!(enhanced("그 그 거"), "그 거");

        // 英文：strong 恒保护；weak 无停顿/逗号/桥接保护，有则折叠；无条件口吃词折叠
        assert_eq!(enhanced("I had had enough"), "I had had enough");
        assert_eq!(
            enhanced("the thing that that man said"),
            "the thing that that man said"
        );
        assert_eq!(enhanced("bye bye"), "bye bye");
        assert_eq!(enhanced("it's so so"), "it's so so");
        assert_eq!(enhanced("so, um, so we went"), "so we went");
        assert_eq!(enhanced("very very good"), "very very good");
        let en_paused = "very very good";
        let mut en_times: Vec<Option<CharTime>> = en_paused
            .chars()
            .enumerate()
            .map(|(i, _)| ct(i as f32 * 0.05, i as f32 * 0.05 + 0.04))
            .collect();
        // 在第二个 "very"（下标 5）前制造 >180ms 停顿
        for (idx, t) in en_times.iter_mut().enumerate().skip(5) {
            let base = 0.50 + (idx - 5) as f32 * 0.05;
            *t = ct(base, base + 0.04);
        }
        assert_eq!(enhanced_timed(en_paused, &en_times), "very good");
        assert_eq!(enhanced("I I think"), "I think");
        assert_eq!(enhanced("the the book"), "the book");

        // 幂等性与直出时间戳不变量
        let sample = "我我金灿灿的，キラキラ，bye bye，so, um, so we went";
        let once = enhanced(sample);
        assert_eq!(enhanced(&once), once);
        let orig: Vec<Option<CharTime>> = sample
            .chars()
            .enumerate()
            .map(|(i, _)| ct(i as f32 * 0.1, i as f32 * 0.1 + 0.08))
            .collect();
        let (out, ts) = clean_disfluencies_with_times(
            sample,
            Some(&orig),
            &DisfluencyConfig::from_enabled(true),
        );
        assert_eq!(out, once);
        assert_eq!(ts.as_ref().map(|v| v.len()), Some(once.chars().count()));
    }

    #[test]
    fn folds_multi_char_stutters_and_bridges_while_protecting_abab() {
        assert_eq!(enhanced("然后，呃，然后我们开始"), "然后我们开始");
        assert_eq!(enhanced("我觉得，嗯，我觉得不行"), "我觉得不行");
        assert_eq!(enhanced("我们我们明天去"), "我们明天去");
        assert_eq!(enhanced("我想我想问一下"), "我想问一下");
        assert_eq!(enhanced("I think I think so"), "I think so");

        for s in [
            "研究研究这个方案",
            "讨论讨论",
            "商量商量",
            "休息休息",
            "可以可以",
            "没有没有",
            "不是不是",
            "I had had enough",
            "the thing that that man said",
        ] {
            assert_eq!(enhanced(s), s, "must protect: {s}");
        }

        assert_eq!(enhanced("研究，呃，研究这个方案"), "研究这个方案");
    }

    #[test]
    fn folds_phonetic_and_bridged_restarts() {
        assert_eq!(
            enhanced("你们的支，你们的知识不可能这么简单"),
            "你们的知识不可能这么简单"
        );
        assert_eq!(enhanced("我要买，我要卖东西"), "我要买，我要卖东西");
        let text = "我要屈，我要去那里";
        let times = [
            ct(0.0, 0.1),
            ct(0.1, 0.2),
            ct(0.2, 0.3),
            ct(0.3, 0.32),
            ct(0.60, 0.70),
            ct(0.70, 0.80),
            ct(0.80, 0.90),
            ct(0.90, 1.00),
            ct(1.00, 1.10),
        ];
        assert_eq!(enhanced_timed(text, &times), "我要去那里");
        assert_eq!(enhanced("春天，春天来了"), "春天，春天来了");
        assert_eq!(enhanced("我们，呃，我们明天去"), "我们明天去");
        for s in ["138138", "123，1234", "三百，三百五十"] {
            assert_eq!(enhanced(s), s, "must keep numerals: {s}");
        }
    }

    #[test]
    fn with_times_preserves_exact_surviving_timestamps_without_diff() {
        let cfg = DisfluencyConfig::from_enabled(true);
        let text = "额，我我我觉得，呃，可以";
        let orig: Vec<Option<CharTime>> = text
            .chars()
            .enumerate()
            .map(|(i, _)| ct(i as f32 * 0.1, i as f32 * 0.1 + 0.08))
            .collect();
        let (out, out_times) = clean_disfluencies_with_times(text, Some(&orig), &cfg);
        assert_eq!(out, "我觉得，可以");
        let ts = out_times.expect("enhanced mode returns tracked times");
        assert_eq!(ts.len(), out.chars().count());
        // 第一字「我」保留的是原下标 2，末字「以」保留原下标 11
        assert_eq!(ts[0], orig[2]);
        assert_eq!(ts[ts.len() - 1], orig[text.chars().count() - 1]);
    }

    #[test]
    fn enhanced_is_idempotent_and_preserves_char_time_invariant() {
        let samples = [
            "额，我觉得，呃，我们我们明天，嗯，明天去公园，呃。",
            "然后，呃，然后你们的支，你们的知识不可能这样。",
            "I, um, I think I think we should go, um.",
            "我我我觉得金灿灿的，对对对。",
            "研究研究，然后然后可以可以。",
        ];
        for s in samples {
            let once = enhanced(s);
            let twice = enhanced(&once);
            assert_eq!(
                twice, once,
                "not idempotent for {s:?}: once={once:?} twice={twice:?}"
            );
            let orig_times: Vec<Option<CharTime>> = s
                .chars()
                .enumerate()
                .map(|(i, _)| ct(i as f32 * 0.1, (i + 1) as f32 * 0.1))
                .collect();
            let (out_with_t, direct_ts) = clean_disfluencies_with_times(
                s,
                Some(&orig_times),
                &DisfluencyConfig::from_enabled(true),
            );
            assert_eq!(out_with_t, once);
            assert_eq!(
                direct_ts.as_ref().map(|v| v.len()),
                Some(once.chars().count())
            );
            let transferred = char_times::transfer(s, &orig_times, &once);
            assert_eq!(transferred.len(), once.chars().count());
        }
    }
}
