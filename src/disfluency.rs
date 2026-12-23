//! 增强版口水词 / 结巴 / 重复字词清理模块（方案 A + B：规则分层 + 拼音前缀 + 可选 `CharTime` 停顿特征）。
//!
//! 设计约束：
//! - 纯函数、无 IO、无新增模型、幂等收敛；
//! - `DisfluencyMode::Conservative` 完全委托给 [`crate::text_normalizer::strip_fillers_conservative`]，
//!   保证未开启增强开关的存量终端与默认行为逐位零回归；
//! - `DisfluencyMode::Enhanced`（由协议参数 `parameters.feiyin.enhanced_disfluency` 控制）覆盖：
//!   1. 句前、句中（逗号后/双侧隔离/纯犹豫音）、句尾纯犹豫语气词（严格保护 `啊/吧/呀/呢/啦/嘛/额外/余额` 等实义词）；
//!   2. 记录被摘犹豫词的桥接位置（`filler_before`）与 `CharTime` 停顿/拖音信号，解决夹杂口水词的重复断裂；
//!   3. 分层结巴折叠：保护 AA/ABB/ABAB 正常叠词、应答与数字；**无停顿单字 2 连叠一律不折叠**（保护 `金灿灿`/`傻兮兮` 等词）；
//!   4. 增强整段重复与「说一半重说」（支持桥接/停顿前缀及中文同音末字拼音前缀）；
//!   5. 清理折叠后残留的多余逗号、句首/句尾孤立逗号与多余空格。

use pinyin::ToPinyin;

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

/// 统一入口：支持可选逐字时间，返回清理后的文本（调用方沿用 `char_times::transfer` 搬时间）。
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
        DisfluencyMode::Enhanced => clean_enhanced(text, times, cfg),
    }
}

/// 迭代最多 4 轮至不动点，确保规则组合后幂等且无残留分隔符。
fn clean_enhanced(
    text: &str,
    times: Option<&[Option<CharTime>]>,
    cfg: &DisfluencyConfig,
) -> String {
    let mut state = TrackedText::new(text, times);
    for _ in 0..4 {
        let mut changed = false;
        changed |= pass_strip_fillers(&mut state);
        changed |= pass_collapse_stutters(&mut state, cfg);
        changed |= pass_collapse_long_repeats(&mut state, cfg);
        changed |= pass_collapse_restarts(&mut state, cfg);
        changed |= pass_cleanup_punct_and_spaces(&mut state);
        if !changed {
            break;
        }
    }
    state.into_string()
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

    fn apply_deletions(&mut self, deleted: &[bool], mark_filler_after: bool) -> bool {
        let n = self.chars.len();
        if !deleted.iter().any(|&d| d) {
            return false;
        }
        let mut new_chars = Vec::with_capacity(n);
        let mut new_times = self.times.as_ref().map(|_| Vec::with_capacity(n));
        let mut new_filler = Vec::with_capacity(n);
        let mut pending_filler = false;

        for i in 0..n {
            if deleted[i] {
                if mark_filler_after || self.filler_before[i] {
                    pending_filler = true;
                }
                continue;
            }
            new_chars.push(self.chars[i]);
            if let (Some(dst), Some(src)) = (new_times.as_mut(), self.times.as_ref()) {
                dst.push(src[i]);
            }
            new_filler.push(self.filler_before[i] || pending_filler);
            pending_filler = false;
        }

        self.chars = new_chars;
        self.times = new_times;
        self.filler_before = new_filler;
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

    fn into_string(self) -> String {
        self.chars.into_iter().collect()
    }
}

// ============================================================
// 词表与字符分类
// ============================================================

/// 中文 T1 纯犹豫音：几乎不作正常实义词，句首/句中/句尾均可在无边界下摘除。
const FILLER_ZH_T1: &[&str] = &["呃啊", "嗯哼", "呃", "嗯"];

/// 中文 T2 边界受控犹豫词：必须具备边界/双侧隔离才摘，防止误伤 `额外`/`额度`/`额头`/`唉声叹气`/`呐喊`。
const FILLER_ZH_T2: &[&str] = &["额", "啊", "哦", "噢", "唉", "诶", "欸", "呐", "唔", "嘶"];

/// 中文多字填充语：仅句首或双侧标点/空白隔离时摘除（保留实义用法如 `我的意思就是说…`）。
const FILLER_ZH_ISOLATED_MULTI: &[&str] = &["那个啥", "怎么说呢", "咋说呢", "就是说"];

/// 句尾带分隔（`，/、/空白`）时允许摘除的纯犹豫词；刻意不含 `啊/吧/呀/呢/啦/嘛/哦/噢`。
const FILLER_ZH_TRAILING_WITH_SEP: &[&str] = &["呃啊", "嗯哼", "呃", "嗯", "额", "唔"];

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

/// 高置信单字结巴表（仅在 ≥3 连，或 2 连且有停顿/拖音/逗号/口水词桥接时折叠；无停顿 2 连绝不折叠）。
const SINGLE_STUTTER_ZH: &[char] = &[
    '我', '你', '他', '她', '它', '这', '那', '就', '也', '都', '在', '去', '要', '想', '把', '被',
    '给', '会', '能', '先', '再', '又', '很', '太', '不', '没',
];

/// 受保护的单字重复（拟声、笑声、应答、语气词、亲属称谓、常用 AA 叠词），≥3 连亦不折。
const PROTECTED_SINGLE_REPEAT_ZH: &[char] = &[
    '哈', '嘿', '呵', '嘻', '呜', '哇', '啪', '咚', '滴', '咔', '喵', '汪', '对', '好', '行', '是',
    '嗯', '哦', '噢', '啊', '哎', '谢', '爸', '妈', '哥', '姐', '弟', '妹', '爷', '奶', '叔', '姨',
    '刚', '常', '慢', '天', '年', '人', '个', '看', '想', '试', '说', '走', '听', '问', '聊', '尝',
    '坐', '站', '等', '歇', '停',
];

/// 无条件可折叠的中文 2–4 字话语标记 / 句首启始词重复（刻意排除 `可以`/`没有`/`不是` 等常见肯定/否定应答重叠）。
const REPEAT_ZH_UNCONDITIONAL: &[&str] = &[
    "然后",
    "就是",
    "那个",
    "这个",
    "所以",
    "反正",
    "其实",
    "就是说",
    "主要是",
    "其实是",
    "我们",
    "你们",
    "他们",
    "咱们",
    "我想",
    "我要",
    "我觉得",
    "我认为",
    "因为",
    "如果",
    "但是",
    "不过",
    "应该",
    "需要",
    "大概",
    "基本上",
];

/// 受保护的中文 ABAB 动词重叠词（仅无停顿/无口水词桥接时保护；如有明显停顿/桥接仍可判为结巴）。
const PROTECTED_ABAB_ZH: &[&str] = &[
    "研究", "讨论", "商量", "休息", "考虑", "打扫", "收拾", "检查", "核对", "确认", "沟通", "交流",
    "体验", "感受", "观察", "学习", "练习", "活动", "放松", "冷静", "分析", "整理", "复习", "预习",
    "锻炼", "庆祝", "准备", "介绍", "了解", "安排", "咨询", "比较", "参考", "试探", "打听", "核实",
    "核查", "协调", "尝尝", "琢磨", "排查", "复核", "测试", "验证",
];

/// 无条件可折叠的英文单词（排除 `had`/`that`/`very` 等合法双词重复）。
const REPEAT_EN_UNCONDITIONAL: &[&str] = &[
    "i", "the", "a", "an", "and", "so", "but", "like", "you", "we", "it", "to", "in", "of", "on",
    "is", "are", "was", "for", "with", "my", "our", "they", "he", "she", "this",
];
const PROTECTED_EN_DOUBLE: &[&str] = &["had", "that", "very"];

const REPEAT_JA_UNCONDITIONAL: &[&str] = &["その", "あの", "えー", "まあ", "なんか", "ちょっと"];
const REPEAT_KO_UNCONDITIONAL: &[&str] = &["그", "저", "음", "어", "막", "좀"];

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

fn is_han_char(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

fn is_hangul_char(c: char) -> bool {
    matches!(c as u32, 0xAC00..=0xD7AF | 0x1100..=0x11FF)
}

fn is_sentence_end(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | '；' | ';')
}

fn is_clause_sep(c: char) -> bool {
    matches!(c, '，' | ',' | '、')
}

fn is_any_punct_sep(c: char) -> bool {
    is_sentence_end(c) || is_clause_sep(c) || matches!(c, '：' | ':')
}

fn is_filler_boundary(c: char) -> bool {
    c.is_whitespace() || is_any_punct_sep(c)
}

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

fn char_pinyin_plain(c: char) -> Option<&'static str> {
    if !is_han_char(c) {
        return None;
    }
    c.to_pinyin().map(|p| p.plain())
}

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

fn starts_with_ascii_ci(chars: &[char], k: usize, tok: &str) -> Option<usize> {
    let mut len = 0usize;
    for tc in tok.chars() {
        if k + len >= chars.len() || !chars[k + len].eq_ignore_ascii_case(&tc) {
            return None;
        }
        len += 1;
    }
    Some(len)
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

fn match_filler_at(chars: &[char], k: usize) -> Option<FillerHit> {
    let mut best: Option<FillerHit> = None;
    let mut consider = |hit: FillerHit| {
        if best.map_or(true, |b| hit.len > b.len) {
            best = Some(hit);
        }
    };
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
            let trail_sep = FILLER_ZH_TRAILING_WITH_SEP.contains(&tok);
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
    for &tok in FILLER_EN_PURE {
        if let Some(len) = starts_with_ascii_ci(chars, k, tok) {
            if k == 0 || !chars[k - 1].is_ascii_alphanumeric() {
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
    }
    for &tok in FILLER_EN_BOUNDARY {
        if let Some(len) = starts_with_ascii_ci(chars, k, tok) {
            if k == 0 || !chars[k - 1].is_ascii_alphanumeric() {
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
    best
}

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

fn is_ascii_span(chars: &[char], start: usize, end_excl: usize) -> bool {
    start < end_excl
        && chars[start..end_excl]
            .iter()
            .all(|c| c.is_ascii_alphabetic())
}

// ============================================================
// Pass 1：句前 / 句中 / 句尾纯犹豫语气词摘除
// ============================================================

fn pass_strip_fillers(state: &mut TrackedText) -> bool {
    let chars = &state.chars;
    let n = chars.len();
    let mut deleted = vec![false; n];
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
                // 对英文 `um/uh` 后接空格，仅吃掉后续空白/逗号；非纯隔离语也按边界处理。
                for d in &mut deleted[i..cur] {
                    *d = true;
                }
                let mut trail = cur;
                while trail < n && (chars[trail].is_whitespace() || is_clause_sep(chars[trail])) {
                    deleted[trail] = true;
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
                // 跳过后续空白观察下一个非空白字符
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
                    // 若后接句末标点或EOF，同时吃掉前面紧邻的逗号/顿号及空白
                    if look >= n || is_sentence_end(chars[look]) {
                        let mut prev = i;
                        while prev > 0 && chars[prev - 1].is_whitespace() {
                            deleted[prev - 1] = true;
                            prev -= 1;
                        }
                        if prev > 0 && is_clause_sep(chars[prev - 1]) {
                            deleted[prev - 1] = true;
                        }
                    }
                    for d in &mut deleted[i..end] {
                        *d = true;
                    }
                    // 若是「，呃，」，中文保留前导逗号；双侧逗号隔离的英文纯犹豫词（`I, um, think`）去掉前导逗号，避免残留 `I, think`。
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
                                prev -= 1;
                            }
                            if prev > 0 && is_clause_sep(chars[prev - 1]) {
                                deleted[prev - 1] = true;
                            }
                            // 保留一个空格分隔英文单词（如 `I` 与 `think`）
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
                    // 观察是否在句尾（紧接可选空白 + 句末标点/EOF）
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
                            // 句尾英文 `um`/`uh` 若紧邻前词空白则一并吃掉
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
                        i = end;
                        continue;
                    }
                }
            } else if hit.is_trailing_with_sep && i > 0 {
                // 句尾带空白分隔的纯犹豫词：`我觉得行 额。` / `That's fine er.`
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
                    i = end;
                    continue;
                }
            }
        }

        at_sentence_start = is_sentence_end(c);
        after_clause_sep = is_clause_sep(c);
        i += 1;
    }

    state.apply_deletions(&deleted, true)
}

// ============================================================
// 逻辑单元视图（供规则 B/C/D 共用）
// ============================================================

#[derive(Clone, Debug)]
struct Unit {
    /// 用于字面对比的文本（ASCII 转小写）。
    key: String,
    /// 字符起始与结束下标（开区间）。
    start: usize,
    end: usize,
    /// 是否为单汉字/假名连写单元。
    is_cjk: bool,
    /// 若为单汉字，无声调拼音。
    pinyin: Option<&'static str>,
    /// 是否与前一个 Unit 之间隔了逗号/顿号（不含句末标点）。
    sep_has_comma: bool,
    /// 是否与前一个 Unit 之间跨过了句末标点。
    crossed_sentence_end: bool,
    /// 是否与前一个 Unit 之间曾被摘除过犹豫词。
    crossed_filler: bool,
}

fn build_units(state: &TrackedText) -> Vec<Unit> {
    let chars = &state.chars;
    let n = chars.len();
    let mut units = Vec::new();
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
            let key: String = chars[start..i]
                .iter()
                .map(|ch| ch.to_ascii_lowercase())
                .collect();
            units.push(Unit {
                key,
                start,
                end: i,
                is_cjk: false,
                pinyin: None,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
            sep_comma = false;
            sep_sent = false;
            sep_filler = false;
        } else if is_hangul_char(c) {
            let start = i;
            while i < n && is_hangul_char(chars[i]) {
                if i > start {
                    sep_filler |= state.filler_before[i];
                }
                i += 1;
            }
            let key: String = chars[start..i].iter().collect();
            units.push(Unit {
                key,
                start,
                end: i,
                is_cjk: false,
                pinyin: None,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
            sep_comma = false;
            sep_sent = false;
            sep_filler = false;
        } else if is_cjk_char(c) {
            units.push(Unit {
                key: c.to_string(),
                start: i,
                end: i + 1,
                is_cjk: true,
                pinyin: char_pinyin_plain(c),
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
            i += 1;
            sep_comma = false;
            sep_sent = false;
            sep_filler = false;
        } else {
            // 其他符号（引号、括号等）作为独立阻断单元保留，避免跨括号误折
            units.push(Unit {
                key: c.to_string(),
                start: i,
                end: i + 1,
                is_cjk: false,
                pinyin: None,
                sep_has_comma: sep_comma,
                crossed_sentence_end: sep_sent,
                crossed_filler: sep_filler,
            });
            i += 1;
            sep_comma = false;
            sep_sent = false;
            sep_filler = false;
        }
    }
    units
}

fn has_pause_or_prolong(
    state: &TrackedText,
    prev: &Unit,
    next: &Unit,
    cfg: &DisfluencyConfig,
) -> bool {
    if let Some(gap) = state.gap_ms(prev.end, next.start) {
        if gap >= cfg.stutter_gap_ms {
            return true;
        }
    }
    if let Some(dur) = state.dur_ms(prev.start, prev.end) {
        // 单字或短词拖音阈值按字数近似缩放
        let len = (prev.end - prev.start).max(1) as f32;
        if dur >= cfg.prolong_char_ms * len {
            return true;
        }
    }
    false
}

fn units_match(a: &[Unit], b: &[Unit]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.key == y.key)
}

fn is_cjk_run(units: &[Unit]) -> bool {
    !units.is_empty() && units.iter().all(|u| u.is_cjk)
}

fn join_keys(units: &[Unit]) -> String {
    let mut s = String::new();
    for u in units {
        s.push_str(&u.key);
    }
    s
}

fn is_periodic_keys(units: &[Unit]) -> bool {
    let l = units.len();
    l > 0 && (1..l).any(|p| l % p == 0 && (0..l).all(|i| units[i].key == units[i % p].key))
}

fn has_letters(units: &[Unit]) -> bool {
    units.iter().any(|u| {
        u.key
            .chars()
            .any(|c| c.is_alphabetic() || is_cjk_char(c) || is_hangul_char(c))
    })
}

fn is_all_cn_numerals(units: &[Unit]) -> bool {
    !units.is_empty() && units.iter().all(|u| u.key.chars().all(is_cn_numeral_char))
}

fn has_internal_sentence_end(units: &[Unit], start: usize, end_excl: usize) -> bool {
    (start + 1..end_excl).any(|k| units[k].crossed_sentence_end)
}

// ============================================================
// Pass 3：分层结巴折叠（严格遵守「无停顿单字 2 连叠不折叠」）
// ============================================================

fn pass_collapse_stutters(state: &mut TrackedText, cfg: &DisfluencyConfig) -> bool {
    let units = build_units(state);
    let m = units.len();
    if m < 2 {
        return false;
    }
    let mut deleted = vec![false; state.chars.len()];
    let mut i = 0usize;

    while i < m {
        let u = &units[i];
        // A) 非 CJK 词（英文 / 韩文）重复
        if !u.is_cjk {
            let is_en = u.key.chars().all(|c| c.is_ascii_alphabetic());
            let is_ko = u.key.chars().all(is_hangul_char);
            if is_en || is_ko {
                let is_protected = is_en && PROTECTED_EN_DOUBLE.contains(&u.key.as_str());
                let unconditional = if is_en {
                    REPEAT_EN_UNCONDITIONAL.contains(&u.key.as_str())
                } else {
                    REPEAT_KO_UNCONDITIONAL.contains(&u.key.as_str())
                };
                let mut cnt = 1usize;
                let mut last = i;
                while last + 1 < m {
                    let next = &units[last + 1];
                    if next.crossed_sentence_end || next.key != u.key {
                        break;
                    }
                    let evidence = next.crossed_filler
                        || state.any_filler_between(units[last].end, next.start + 1)
                        || has_pause_or_prolong(state, &units[last], next, cfg);
                    if !is_protected && (unconditional || evidence) {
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
                    i = last + 1;
                    continue;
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
            if !is_cjk_run(&units[i..i + p]) || !is_cjk_run(&units[i + p..i + 2 * p]) {
                continue;
            }
            if has_internal_sentence_end(&units, i, i + p)
                || units[i + p].crossed_sentence_end
                || has_internal_sentence_end(&units, i + p, i + 2 * p)
            {
                continue;
            }
            if !units_match(&units[i..i + p], &units[i + p..i + 2 * p]) {
                continue;
            }
            let word = join_keys(&units[i..i + p]);
            // 周期串（如 `哈哈哈哈` / `对对对对`）跳过，交给单字规则/保护表
            if is_periodic_keys(&units[i..i + p]) {
                continue;
            }
            let unconditional = REPEAT_ZH_UNCONDITIONAL.contains(&word.as_str())
                || REPEAT_JA_UNCONDITIONAL.contains(&word.as_str());
            let protected_abab = PROTECTED_ABAB_ZH.contains(&word.as_str());

            let next_head = &units[i + p];
            let prev_tail = &units[i + p - 1];
            let has_filler_bridge = next_head.crossed_filler
                || state.any_filler_between(prev_tail.end, next_head.start + 1);
            let has_pause = has_pause_or_prolong(state, prev_tail, next_head, cfg);

            let allowed = if protected_abab {
                // 正常动词 ABAB 重叠只在有口水词桥接或明显犹豫停顿时才折叠
                has_filler_bridge || has_pause
            } else {
                unconditional || has_filler_bridge || has_pause
            };
            if !allowed {
                continue;
            }
            // 一次折尽连续多份
            let mut cnt = 2usize;
            while i + (cnt + 1) * p <= m {
                let b0 = i + cnt * p;
                if units[b0].crossed_sentence_end
                    || has_internal_sentence_end(&units, b0, b0 + p)
                    || !units_match(&units[i..i + p], &units[b0..b0 + p])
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
            i += cnt * p;
            folded_multi = true;
            break;
        }
        if folded_multi {
            continue;
        }

        // C) 中文单字结巴：
        //    - 受保护单字（`哈/对/好/是/爸/妈/看/想/...`）绝不折叠；
        //    - 非保护单字连续 ≥3 次：折叠为 1 个（`我我我觉得` → `我觉得`）；
        //    - **无停顿单字 2 连叠一律不折叠**（保护 `金灿灿`/`傻兮兮` 等词）；
        //    - 仅当命中 `SINGLE_STUTTER_ZH` 且（有明显停顿/拖音 或 口水词桥接 或 逗号隔开）时，才折叠 2 连叠。
        let ch = match u.key.chars().next() {
            Some(c) if u.key.chars().count() == 1 && is_han_char(c) => c,
            _ => {
                i += 1;
                continue;
            }
        };
        if PROTECTED_SINGLE_REPEAT_ZH.contains(&ch) || is_cn_numeral_char(ch) {
            i += 1;
            continue;
        }
        let mut cnt = 1usize;
        let mut last = i;
        while last + 1 < m {
            let next = &units[last + 1];
            if next.crossed_sentence_end || !next.is_cjk || next.key != u.key {
                break;
            }
            cnt += 1;
            last += 1;
        }
        if cnt >= 3 {
            for d in &mut deleted[u.end..units[last].end] {
                *d = true;
            }
            i = last + 1;
            continue;
        }
        if cnt == 2 && SINGLE_STUTTER_ZH.contains(&ch) {
            let next = &units[i + 1];
            let has_filler_bridge =
                next.crossed_filler || state.any_filler_between(u.end, next.start + 1);
            let has_pause = has_pause_or_prolong(state, u, next, cfg);
            let has_comma = next.sep_has_comma;
            if has_filler_bridge || has_pause || has_comma {
                for d in &mut deleted[u.end..next.end] {
                    *d = true;
                }
                i += 2;
                continue;
            }
        }
        i += 1;
    }

    state.apply_deletions(&deleted, false)
}

// ============================================================
// Pass 4a：整段一字不差重复折叠（扩展：中文 ≥5 字；英文 ≥2 词需桥接/逗号/停顿或 ≥3 词）
// ============================================================

fn pass_collapse_long_repeats(state: &mut TrackedText, cfg: &DisfluencyConfig) -> bool {
    let units = build_units(state);
    let m = units.len();
    if m < 2 {
        return false;
    }
    let mut deleted = vec![false; state.chars.len()];
    let mut t = 0usize;

    while t < m {
        let max_l = (m - t) / 2;
        let mut chosen = 0usize;
        for l in (1..=max_l).rev() {
            if !units_match(&units[t..t + l], &units[t + l..t + 2 * l]) {
                continue;
            }
            let seg = &units[t..t + l];
            if !has_letters(seg) || is_periodic_keys(seg) {
                continue;
            }
            let cjk_cnt = seg.iter().filter(|u| u.is_cjk).count();
            let foldable = if cjk_cnt > 0 {
                let char_len: usize = seg.iter().map(|u| u.key.chars().count()).sum();
                char_len >= 5
            } else if l >= 3 {
                true
            } else if l == 2 {
                let next_head = &units[t + l];
                let prev_tail = &units[t + l - 1];
                let en_starter = matches!(
                    seg[0].key.as_str(),
                    "i" | "we"
                        | "you"
                        | "they"
                        | "he"
                        | "she"
                        | "it"
                        | "there"
                        | "that"
                        | "this"
                        | "so"
                        | "but"
                        | "and"
                        | "well"
                );
                en_starter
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
        t += cnt * chosen;
    }

    state.apply_deletions(&deleted, false)
}

// ============================================================
// Pass 4b：增强「说一半重说」（支持逗号/桥接/停顿前缀 + 同音末字拼音前缀）
// ============================================================

fn prefix_matches(prev: &[Unit], next: &[Unit], phonetic_ok: bool) -> bool {
    if next.len() <= prev.len() || prev.is_empty() {
        return false;
    }
    if units_match(prev, &next[..prev.len()]) {
        return true;
    }
    if !phonetic_ok {
        return false;
    }
    // 仅允许中文前缀除最后一个字外字面完全相同，且末字无声调拼音相同（如 `你们的支` vs `你们的知识`）
    if prev.len() < 3 || !is_cjk_run(prev) || !is_cjk_run(&next[..prev.len()]) {
        return false;
    }
    if !units_match(&prev[..prev.len() - 1], &next[..prev.len() - 1]) {
        return false;
    }
    let last_p = &prev[prev.len() - 1];
    let last_n = &next[prev.len() - 1];
    if last_p.key == last_n.key {
        return true;
    }
    matches!((last_p.pinyin, last_n.pinyin), (Some(a), Some(b)) if a == b)
}

fn pass_collapse_restarts(state: &mut TrackedText, cfg: &DisfluencyConfig) -> bool {
    let units = build_units(state);
    let m = units.len();
    if m < 3 {
        return false;
    }
    // 先按标点切成段（范围：[unit_start, unit_end_excl)）
    let mut segs: Vec<(usize, usize)> = Vec::new();
    let mut s = 0usize;
    for i in 1..m {
        if units[i].sep_has_comma || units[i].crossed_sentence_end {
            segs.push((s, i));
            s = i;
        }
    }
    segs.push((s, m));

    let mut deleted = vec![false; state.chars.len()];
    // 1) 标点分隔的相邻段重说
    for k in 0..segs.len().saturating_sub(1) {
        let (p0, p1) = segs[k];
        let (n0, n1) = segs[k + 1];
        if p0 >= p1 || n0 >= n1 || units[n0].crossed_sentence_end {
            continue;
        }
        let prev = &units[p0..p1];
        let next = &units[n0..n1];
        if !has_letters(prev) || is_periodic_keys(prev) || is_all_cn_numerals(prev) {
            continue;
        }
        let has_filler_bridge = units[n0].crossed_filler
            || state.any_filler_between(units[p1 - 1].end, units[n0].start + 1);
        let has_pause = has_pause_or_prolong(state, &units[p1 - 1], &units[n0], cfg);
        let cjk_cnt = prev.iter().filter(|u| u.is_cjk).count();
        let len_ok = if cjk_cnt > 0 {
            let chars_len: usize = prev.iter().map(|u| u.key.chars().count()).sum();
            chars_len >= 3 || (chars_len == 2 && (has_filler_bridge || has_pause))
        } else {
            prev.len() >= 2
        };
        if !len_ok {
            continue;
        }
        // 同音末字近似重说：无停顿/桥接时要求 ≥4 字（防 `我要买，我要卖东西` 误删）；有停顿/桥接 ≥3 字即可
        let phonetic_ok = cfg.phonetic_restart
            && (prev.len() >= 4 || (prev.len() >= 3 && (has_filler_bridge || has_pause)));
        if prefix_matches(prev, next, phonetic_ok) {
            for d in &mut deleted[units[p0].start..units[n0].start] {
                *d = true;
            }
        }
    }

    // 2) 无逗号但有口水词桥接/明显停顿的段内重说（如 `你们的知 你们的知识`）
    for k in 0..segs.len() {
        let (seg_s, seg_e) = segs[k];
        let mut i = seg_s;
        while i + 3 <= seg_e {
            let mut matched_len = 0usize;
            for l in (2..=(seg_e - i) / 2).rev() {
                let split = i + l;
                if units[split].crossed_sentence_end {
                    continue;
                }
                let prev = &units[i..split];
                if !has_letters(prev) || is_periodic_keys(prev) || is_all_cn_numerals(prev) {
                    continue;
                }
                let has_filler_bridge = units[split].crossed_filler
                    || state.any_filler_between(units[split - 1].end, units[split].start + 1);
                let has_pause = has_pause_or_prolong(state, &units[split - 1], &units[split], cfg);
                if !(has_filler_bridge || has_pause) {
                    continue;
                }
                let cjk_cnt = prev.iter().filter(|u| u.is_cjk).count();
                if cjk_cnt > 0 && prev.len() < 2 {
                    continue;
                }
                let next = &units[split..seg_e];
                let phonetic_ok = cfg.phonetic_restart && prev.len() >= 3;
                if prefix_matches(prev, next, phonetic_ok) {
                    matched_len = l;
                    break;
                }
            }
            if matched_len > 0 {
                for d in &mut deleted[units[i].start..units[i + matched_len].start] {
                    *d = true;
                }
                i += matched_len;
            } else {
                i += 1;
            }
        }
    }

    state.apply_deletions(&deleted, false)
}

// ============================================================
// Pass 5：标点与空白收整
// ============================================================

fn pass_cleanup_punct_and_spaces(state: &mut TrackedText) -> bool {
    let chars = &state.chars;
    let n = chars.len();
    let mut deleted = vec![false; n];

    // 1) 去文本开头的孤立逗号/顿号/空白
    let mut i = 0usize;
    while i < n && (chars[i].is_whitespace() || is_clause_sep(chars[i])) {
        deleted[i] = true;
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
            // 连续逗号/顿号只留第一个
            if is_clause_sep(pc) && is_clause_sep(c) {
                deleted[idx] = true;
                continue;
            }
            // 句末标点后的孤立逗号/顿号删掉
            if is_sentence_end(pc) && is_clause_sep(c) {
                deleted[idx] = true;
                continue;
            }
            // 逗号/顿号紧接句末标点：删逗号保留句末标点
            if is_clause_sep(pc) && is_sentence_end(c) {
                deleted[p] = true;
            }
            // 连续空白折叠为 1 个
            if pc.is_whitespace() && c.is_whitespace() {
                deleted[idx] = true;
                continue;
            }
            // 标点前多余空格删掉
            if pc.is_whitespace() && (is_clause_sep(c) || is_sentence_end(c)) {
                deleted[p] = true;
            }
        }
        prev_kept = Some(idx);
    }

    // 2) 去末尾多余逗号/顿号/空白（保留句末标点）
    let mut tail = n;
    while tail > 0 {
        let idx = tail - 1;
        if deleted[idx] {
            tail -= 1;
            continue;
        }
        if chars[idx].is_whitespace() || is_clause_sep(chars[idx]) {
            deleted[idx] = true;
            tail -= 1;
        } else {
            break;
        }
    }

    state.apply_deletions(&deleted, false)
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
    fn respects_no_pause_single_char_double_repeat_rule() {
        // 用户明确要求：无停顿单字 2 连叠不折叠（保护金灿灿、傻兮兮等）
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
            "我我觉得可以",
            "那那个方案",
            "这这个东西",
        ] {
            assert_eq!(enhanced(s), s, "must NOT fold no-pause 2-repeat: {s}");
        }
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
    fn folds_single_double_repeat_only_with_pause_or_bridge() {
        // 带 260ms 停顿的单字 2 连叠 -> 折叠
        let text = "我我想去";
        let times = [ct(0.0, 0.1), ct(0.36, 0.46), ct(0.46, 0.56), ct(0.56, 0.66)];
        assert_eq!(enhanced_timed(text, &times), "我想去");

        // 连读无停顿（40ms 间隔）-> 不折
        let fast = [ct(0.0, 0.1), ct(0.14, 0.24), ct(0.24, 0.34), ct(0.34, 0.44)];
        assert_eq!(enhanced_timed(text, &fast), "我我想去");

        // 逗号 / 口水词桥接的代词 2 连叠 -> 折叠
        assert_eq!(enhanced("我，呃，我觉得可以"), "我觉得可以");
        assert_eq!(enhanced("我，我想去"), "我想去");
    }

    #[test]
    fn folds_multi_char_stutters_and_bridges_while_protecting_abab() {
        assert_eq!(enhanced("然后，呃，然后我们开始"), "然后我们开始");
        assert_eq!(enhanced("我觉得，嗯，我觉得不行"), "我觉得不行");
        assert_eq!(enhanced("我们我们明天去"), "我们明天去");
        assert_eq!(enhanced("我想我想问一下"), "我想问一下");
        assert_eq!(enhanced("I think I think so"), "I think so");

        // 保护正常 ABAB 动词重叠和肯定/否定应答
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

        // 但若 ABAB 中间夹了口水词，应识别为结巴
        assert_eq!(enhanced("研究，呃，研究这个方案"), "研究这个方案");
    }

    #[test]
    fn folds_phonetic_and_bridged_restarts() {
        // 4 字以上末字同音截断半词
        assert_eq!(
            enhanced("你们的支，你们的知识不可能这么简单"),
            "你们的知识不可能这么简单"
        );
        // 3 字无停顿不同形（防「我要买，我要卖东西」误删）
        assert_eq!(enhanced("我要买，我要卖东西"), "我要买，我要卖东西");
        // 3 字带明显停顿同音重说 -> 折叠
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
        // 2 字无停顿保留
        assert_eq!(enhanced("春天，春天来了"), "春天，春天来了");
        // 2 字口水词桥接折叠
        assert_eq!(enhanced("我们，呃，我们明天去"), "我们明天去");
        // 数字保护
        for s in ["138138", "123，1234", "三百，三百五十"] {
            assert_eq!(enhanced(s), s, "must keep numerals: {s}");
        }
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
            let transferred = char_times::transfer(s, &orig_times, &once);
            assert_eq!(transferred.len(), once.chars().count());
        }
    }
}
