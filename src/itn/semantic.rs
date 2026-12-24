//! 声明式语义保留与 `1`→`一` 还原规则模块（PR-B）。
//!
//! 将原本分散在主循环里的 4 套补丁（指示代词闸门 / 列举结构 / 虚指短语 / 程度副词「一点」）
//! 统一收口为配置驱动的语义框匹配，实现：
//! 1. **整段判定、消除撕裂**（如 `这一点一刻` 整体保留为 `这一点一刻`，不再输出 `这一点1刻`）；
//! 2. **统一还原**：模型直接吐出 `这1点`/`这1条`/`这1些`/`那1些`/`有1点`/`第1点`（含可选单空格）时还原回汉字；
//! 3. **配置优先、内置兜底**：外置旧版 `itn-rules.toml` 缺 `[semantic_frames]` 节时自动回落内置规则表，不静默失效。

use serde::Deserialize;

use super::{is_cn_num_char, CompiledRules};

/// 配置文件 `[semantic_frames]` 结构（外置旧版规则表无此节时为 `None`，自动回落内置表）。
#[derive(Debug, Clone, Deserialize, Default)]
pub(super) struct SemanticFrames {
    /// 序数/位置列举框架（`<前缀><数字>[个]<列举量词>`），如 `第一点`、`其中两点`、`前三条`。
    /// 刻意不包含 `章/节/页/名/次`（保持 `第35章`/`第1章`/`第8名`/`第1次` 照常为阿拉伯数字）。
    #[serde(default)]
    pub ordinal_prefixes: Vec<String>,
    #[serde(default)]
    pub ordinal_counters: Vec<String>,
    /// 指示/补充框架（`<前缀>[ ]<一/1>[个]<量词>`）：
    /// `这一/那一/哪一/另一/另外一/还有一/再一/每一/某一/这么一/那么一` + 广义指代量词或时间后缀。
    #[serde(default)]
    pub demonstrative_prefixes: Vec<String>,
    /// 任意 1~2 位数字都保持汉字的列举量词（如 `这两方面`、`这一条`、`那一点`）。
    #[serde(default)]
    pub demonstrative_enum_counters: Vec<String>,
    /// 仅单字 `一`/`1` 保持汉字的指代量词/时间后缀（如 `这一页/这一章/这一款/这一层/这一些/那一年/那一刻`；
    /// 非「一」真计数如 `那两年`/`那十年`/`这三页` 仍照常转换）。
    #[serde(default)]
    pub demonstrative_singular_counters: Vec<String>,
    /// 程度/存在/近似副词框（`<前缀><一/1>点`），如 `有一点`/`差一点`/`好一点`/`快一点`/`慢一点`/`还有一点`/`另外一点`。
    /// 后面紧跟钟点后缀（`钟/整/分/秒/半/刻`）时让位给时间规则。
    #[serde(default)]
    pub degree_yi_dian_prefixes: Vec<String>,
}

/// 编译后的语义框架（全部按字符切片并经加载期繁→简归一，最长匹配优先）。
#[derive(Debug, Clone)]
pub(super) struct CompiledSemanticFrames {
    ordinal_prefixes: Vec<Vec<char>>,
    ordinal_counters: Vec<Vec<char>>,
    demonstrative_prefixes: Vec<Vec<char>>,
    demonstrative_enum_counters: Vec<Vec<char>>,
    demonstrative_singular_counters: Vec<Vec<char>>,
    degree_yi_dian_prefixes: Vec<Vec<char>>,
}

impl CompiledSemanticFrames {
    pub(super) fn from_config(raw: &SemanticFrames, mut norm: impl FnMut(&str) -> String) -> Self {
        let mut to_chars = |ws: &[String]| -> Vec<Vec<char>> {
            let mut v: Vec<Vec<char>> = ws
                .iter()
                .map(|w| norm(w).chars().collect::<Vec<char>>())
                .filter(|w| !w.is_empty())
                .collect();
            v.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            v.dedup();
            v
        };
        Self {
            ordinal_prefixes: to_chars(&raw.ordinal_prefixes),
            ordinal_counters: to_chars(&raw.ordinal_counters),
            demonstrative_prefixes: to_chars(&raw.demonstrative_prefixes),
            demonstrative_enum_counters: to_chars(&raw.demonstrative_enum_counters),
            demonstrative_singular_counters: to_chars(&raw.demonstrative_singular_counters),
            degree_yi_dian_prefixes: to_chars(&raw.degree_yi_dian_prefixes),
        }
    }

    pub(super) fn has_ordinal_counter(&self, needle: &[char]) -> bool {
        self.ordinal_counters.iter().any(|w| w.as_slice() == needle)
    }

    pub(super) fn has_ordinal_prefix(&self, needle: &[char]) -> bool {
        self.ordinal_prefixes.iter().any(|w| w.as_slice() == needle)
    }
}

fn longest_at(chars: &[char], at: usize, words: &[Vec<char>]) -> Option<usize> {
    for w in words {
        if chars.get(at..at + w.len()) == Some(w.as_slice()) {
            return Some(w.len()); // words 已按长度降序排列
        }
    }
    None
}

fn small_int_to_hanzi(digits: &[char]) -> Option<String> {
    const D: [&str; 10] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    let mut n: u32 = 0;
    for &c in digits {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((c as u8 - b'0') as u32)?;
    }
    let unit = |u: u32| if u == 0 { "" } else { D[u as usize] };
    Some(match (n / 10, n % 10) {
        (0, 0) => return None,
        (0, u) => D[u as usize].to_string(),
        (1, u) => format!("十{}", unit(u)),
        (t, u) if t < 10 => format!("{}十{}", D[t as usize], unit(u)),
        _ => return None,
    })
}

fn is_clock_tail(c: char, r: &CompiledRules) -> bool {
    if matches!(c, '钟' | '整' | '多' | '过' | '半' | '刻')
        || is_cn_num_char(c)
        || c.is_ascii_digit()
    {
        return true;
    }
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    r.date_specials.contains(s)
}

/// 若在 `at` 处匹配到 `[一二三]刻` 且无 `钟`（避免干扰 `一刻钟`），返回刻模式尾巴字符数。
/// 用于消除 `这一点一刻` / `这一点三刻` 被撕裂成 `这一点1刻` / `这一点3刻` 的半转换。
fn trailing_quarter_tail_len(shadow: &[char], at: usize) -> usize {
    if matches!(shadow.get(at), Some('一' | '二' | '三'))
        && shadow.get(at + 1) == Some(&'刻')
        && shadow.get(at + 2) != Some(&'钟')
    {
        2
    } else {
        0
    }
}

/// 检查在 `i` 处是否命中 `ordinal` / `demonstrative` / `degree_yi_dian` 任一语义保留框。
///
/// 命中返回 `Some((输出文本, 消费的原字符数))`，直接原样保留汉字或把模型吐的 `1`~`99` 还原成汉字。
pub(super) fn match_semantic_keep(
    shadow: &[char],
    orig: &[char],
    i: usize,
    r: &CompiledRules,
) -> Option<(String, usize)> {
    let f = &r.semantic_frames;

    // 1) 指示 / 补充框架（最长匹配优先，包含 `另外` / `还有` / `这么` / `那么` / `这` / `那` / `哪` / `每` / `某` / `另`）。
    if let Some(p) = longest_at(shadow, i, &f.demonstrative_prefixes) {
        if let Some(res) = try_demonstrative_at(shadow, orig, i, p, r) {
            return Some(res);
        }
    }

    // 2) 序数 / 位置列举框架（`第/前/后/上/下/其中`）。
    if let Some(p) = longest_at(shadow, i, &f.ordinal_prefixes) {
        if let Some(res) = try_enum_at(shadow, orig, i, p, &f.ordinal_counters, r, true, false) {
            return Some(res);
        }
    }

    // 3) 程度 / 存在 / 近似副词框（`<前缀>[ ]<一/1>点`），防 `有一点`→`有1点`、`差一点`→`差1点`、`好一点`→`好1点`。
    if let Some(p) = longest_at(shadow, i, &f.degree_yi_dian_prefixes) {
        let mut start = i + p;
        let had_space = shadow.get(start) == Some(&' ');
        if had_space {
            start += 1;
        }
        let is_single_one = matches!(shadow.get(start), Some('一' | '1'))
            && shadow.get(start + 1).is_some_and(|&c| c == '点');
        if is_single_one {
            let after_dian = start + 2;
            // 若点后是钟点后缀（如 `快一点钟了`、`快一点半`、`快一点十五分`），让位给时间规则。
            let clock = shadow.get(after_dian).is_some_and(|&t| is_clock_tail(t, r));
            if !clock {
                let mut out: String = orig[i..i + p].iter().collect();
                out.push('一');
                out.push(orig[start + 1]);
                return Some((out, after_dian - i));
            }
        }
    }

    None
}

fn try_demonstrative_at(
    shadow: &[char],
    orig: &[char],
    i: usize,
    p: usize,
    r: &CompiledRules,
) -> Option<(String, usize)> {
    let f = &r.semantic_frames;
    // 先试「任意 1~2 位数字 + 强列举量词」（`这两方面`、`这一条`、`这2方面`）
    if let Some(res) = try_enum_at(
        shadow,
        orig,
        i,
        p,
        &f.demonstrative_enum_counters,
        r,
        false,
        true,
    ) {
        return Some(res);
    }
    // 再试「仅单字 一/1 + 广义指代量词或时间后缀」（`这一些`、`这1些`、`这一页`、`那一刻`、`那一年半`）
    let mut start = i + p;
    let had_space = shadow.get(start) == Some(&' ');
    if had_space {
        start += 1;
    }
    if !matches!(shadow.get(start), Some('一' | '1')) {
        return None;
    }
    let mut at = start + 1;
    // 若紧跟的是中文数字/进位词（如 `那一百年`、`这一万`），交还数字解析器
    if shadow
        .get(at)
        .is_some_and(|&c| is_cn_num_char(c) || c.is_ascii_digit())
    {
        return None;
    }
    if shadow.get(at) == Some(&' ') {
        at += 1;
    }
    let ge = shadow.get(at) == Some(&'个');
    if ge {
        at += 1;
    }
    let c_len = longest_at(shadow, at, &f.demonstrative_singular_counters)?;
    let counter_chars = &shadow[at..at + c_len];
    let counter_str: String = counter_chars.iter().collect();
    let is_date = r.is_date_suffix(&counter_str);
    // 单字 `一` + 时间后缀：若从 `start` 起实际是多点版本号（如 `这一点一点四`），让位给 version 识别器。
    if is_date && counter_chars == ['点'] {
        if super::version::try_match_version(shadow, start, r).is_some() {
            return None;
        }
        if matches!(shadow.get(at + c_len), Some('钟' | '整' | '过' | '多')) {
            return None;
        }
    }
    // 单字 `一` + 时间后缀：整段输出（若是 `这一点` 且后面跟 `[一二三]刻`，一并包入避免撕裂为 `这一点1刻`）
    let mut consume_end = at + c_len;
    if is_date && counter_chars == ['点'] {
        consume_end += trailing_quarter_tail_len(shadow, consume_end);
    }
    let mut out: String = orig[i..i + p].iter().collect();
    out.push('一');
    if ge {
        out.push(orig[at - 1]);
    }
    for &ch in &orig[at..consume_end] {
        out.push(ch);
    }
    Some((out, consume_end - i))
}

#[allow(clippy::too_many_arguments)]
fn try_enum_at(
    shadow: &[char],
    orig: &[char],
    i: usize,
    p: usize,
    counters: &[Vec<char>],
    r: &CompiledRules,
    allow_arabic_two_digit: bool,
    keep_quarter_tail: bool,
) -> Option<(String, usize)> {
    let mut start = i + p;
    let had_space = shadow.get(start) == Some(&' ');
    if had_space {
        start += 1;
    }
    let cn = shadow[start..]
        .iter()
        .take_while(|&&c| is_cn_num_char(c))
        .count();
    let (number, n) = if cn > 0 {
        (orig[start..start + cn].iter().collect::<String>(), cn)
    } else {
        let ar = shadow[start..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let max_ar = if allow_arabic_two_digit { 2 } else { 2 };
        if !(1..=max_ar).contains(&ar) {
            return None;
        }
        (small_int_to_hanzi(&shadow[start..start + ar])?, ar)
    };
    let mut at = start + n;
    if shadow.get(at) == Some(&' ') {
        at += 1;
    }
    // 禁止吞进 `一点半` / `两点钟` 之外带小数或单位的数字前缀
    let ge = shadow.get(at) == Some(&'个');
    if ge {
        at += 1;
    }
    let c_len = longest_at(shadow, at, counters)?;
    let counter_chars = &shadow[at..at + c_len];
    let counter_str: String = counter_chars.iter().collect();
    if r.is_date_suffix(&counter_str) {
        if let Some(&t) = shadow.get(at + c_len) {
            if is_clock_tail(t, r) {
                if counter_chars == ['点']
                    && number == "一"
                    && super::version::try_match_version(shadow, start, r).is_some()
                {
                    return None;
                }
                // `这一点` 特例：若是 `这一点一刻` / `这一点三刻` 且为单字「一」，整段保护防半转换撕裂；
                // 若是 `这两点钟` / `两点半` / `这一点五`：
                if keep_quarter_tail && number == "一" {
                    let qtail = trailing_quarter_tail_len(shadow, at + c_len);
                    if qtail > 0 {
                        let mut out: String = orig[i..i + p].iter().collect();
                        out.push_str(&number);
                        if ge {
                            out.push(orig[at - 1]);
                        }
                        for &ch in &orig[at..at + c_len + qtail] {
                            out.push(ch);
                        }
                        return Some((out, at + c_len + qtail - i));
                    }
                    // `这一点半` / `这一点五`：仅对非钟点 `钟/整/过/多` 且 `number == "一"` 保持指代读法
                    if !matches!(t, '钟' | '整' | '过' | '多') {
                        let mut out: String = orig[i..i + p].iter().collect();
                        out.push_str(&number);
                        if ge {
                            out.push(orig[at - 1]);
                        }
                        for &ch in &orig[at..at + c_len] {
                            out.push(ch);
                        }
                        return Some((out, at + c_len - i));
                    }
                }
                return None;
            }
        }
    }
    // 消费到量词之前（量词本身留给输出，这里直接输出整段含量词以防二次误伤 `一点`）
    let mut out: String = orig[i..i + p].iter().collect();
    out.push_str(&number);
    if ge {
        out.push(orig[at - 1]);
    }
    for &ch in &orig[at..at + c_len] {
        out.push(ch);
    }
    Some((out, at + c_len - i))
}
