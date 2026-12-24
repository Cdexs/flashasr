//! 多点数字 / 版本号识别器（如 `1.1.4`、`0.9.8`、`v2.0.1`、`一点一点四`、`1点1点4`）。
//!
//! 职责单一：在主循环的小数 / 时间 / 单字路径之前整段识别版本号与多点数字序列，
//! 避免被单个小数点截断或被时间后缀「点」撕裂为 `1.1点四` / `1点1.4点5`。

use super::{chinese_digit_char, is_cn_num_char, CompiledRules};

/// 解析一个版本分段（纯 ASCII 数字，或纯汉字数字段）。
/// 返回 `(阿拉伯数字串, 消费字符数)`。
fn parse_segment(shadow: &[char], start: usize) -> Option<(String, usize)> {
    let first = *shadow.get(start)?;
    if first.is_ascii_digit() {
        let mut end = start;
        while end < shadow.len() && shadow[end].is_ascii_digit() {
            end += 1;
        }
        let s: String = shadow[start..end].iter().collect();
        return Some((s, end - start));
    }
    if !(is_cn_num_char(first) || first == '零' || first == '〇') {
        return None;
    }
    let mut end = start;
    let mut has_unit = false;
    while end < shadow.len() {
        let c = shadow[end];
        if c == '点' || c == '．' || c == '.' {
            break;
        }
        if matches!(c, '十' | '拾' | '百' | '佰' | '千' | '仟') {
            has_unit = true;
            end += 1;
        } else if chinese_digit_char(c).is_some() {
            end += 1;
        } else {
            break;
        }
    }
    if end == start {
        return None;
    }
    // 版本分段不得含 万/亿，且汉字分段要么按逐位串（如 零一/一四），要么按百千进位解析（如 十/十二/二十一）。
    if !has_unit {
        let mut out = String::with_capacity(end - start);
        for &c in &shadow[start..end] {
            out.push(chinese_digit_char(c)?);
        }
        return Some((out, end - start));
    }
    let mut total: u64 = 0;
    let mut digit: u64 = 0;
    let mut has_digit = false;
    for &c in &shadow[start..end] {
        if let Some(dc) = chinese_digit_char(c) {
            digit = (dc as u8 - b'0') as u64;
            has_digit = true;
        } else {
            match c {
                '十' | '拾' => {
                    total += (if has_digit { digit } else { 1 }) * 10;
                    digit = 0;
                    has_digit = false;
                }
                '百' | '佰' => {
                    total += digit * 100;
                    digit = 0;
                    has_digit = false;
                }
                '千' | '仟' => {
                    total += digit * 1000;
                    digit = 0;
                    has_digit = false;
                }
                _ => return None,
            }
        }
    }
    total += digit;
    Some((total.to_string(), end - start))
}

#[inline]
fn is_dot_sep(c: char) -> bool {
    matches!(c, '点' | '．' | '.')
}

/// 跳过前面的可选单个空格检查是否有版本前缀锚点。
fn has_version_prefix(shadow: &[char], start: usize) -> bool {
    if start == 0 {
        return false;
    }
    let mut end = start;
    if shadow[end - 1] == ' ' {
        end -= 1;
        if end == 0 {
            return false;
        }
    }
    let prev = shadow[end - 1];
    if matches!(prev, 'v' | 'V') {
        // 确保是独立 v/V 前缀（如 `v2.0`、`version` 里的 `v` 不算）
        return end == 1 || !shadow[end - 2].is_ascii_alphabetic();
    }
    const PREFIXES: [&[char]; 2] = [&['版', '本', '号'], &['版', '本']];
    PREFIXES
        .iter()
        .any(|p| end >= p.len() && &shadow[end - p.len()..end] == *p)
}

fn has_version_suffix(shadow: &[char], end: usize) -> bool {
    const SUFFIXES: [&[char]; 3] = [&['版', '本'], &['更', '新'], &['版']];
    SUFFIXES
        .iter()
        .any(|s| shadow.get(end..end + s.len()) == Some(*s))
}

fn preceded_by_time_prefix(shadow: &[char], start: usize, r: &CompiledRules) -> bool {
    for p in &r.date_prefixes {
        let len = p.chars().count();
        if start >= len {
            let matches = shadow[start - len..start].iter().copied().eq(p.chars());
            if matches {
                return true;
            }
        }
    }
    false
}

/// 在 `start` 处尝试匹配多点数字 / 版本号。
///
/// 触发条件（二选一）：
/// 1. 至少 2 个点连接 3+ 个数字段（如 `1.1.4`、`0.9.8`、`一点一点四`、`1点1点4`、`一点一点四点五`）；
/// 2. 恰 1 个点连接 2 个数字段，且前接 `v`/`V`/`版本`/`版本号` 或后接 `版本`/`版`/`更新`（如 `v二点零`、`版本一点四`）。
///
/// 反误伤：前接时段词或后接钟点/时间单位（`钟/分/秒/半/刻/时`）时让位给时间规则。
pub(super) fn try_match_version(
    shadow: &[char],
    start: usize,
    r: &CompiledRules,
) -> Option<(String, usize)> {
    // 允许紧邻的字母数字单词中跳过（避免把 `foo1.2` 的中间拆开，但放行 `v1.2` / `V二点零`）
    if start > 0 && shadow[start - 1].is_ascii_alphabetic() {
        let is_v_prefix = matches!(shadow[start - 1], 'v' | 'V')
            && (start == 1 || !shadow[start - 2].is_ascii_alphabetic());
        if !is_v_prefix {
            return None;
        }
    }
    if preceded_by_time_prefix(shadow, start, r) {
        return None;
    }

    let (first_seg, mut consumed) = parse_segment(shadow, start)?;
    let mut parts: Vec<String> = vec![first_seg];
    let mut pos = start + consumed;

    while pos < shadow.len() && is_dot_sep(shadow[pos]) {
        let Some((seg, seg_len)) = parse_segment(shadow, pos + 1) else {
            break;
        };
        parts.push(seg);
        pos += 1 + seg_len;
        consumed = pos - start;
    }

    let seg_count = parts.len();
    if seg_count < 2 {
        return None;
    }
    // 末段紧跟时间后缀（如 `一点一分` / `一点十分` / `一点二秒` / `一点半` / `一点三刻` / `一点钟`）让位给时间规则。
    if let Some(&next) = shadow.get(pos) {
        if matches!(next, '钟' | '分' | '秒' | '半' | '刻' | '时' | '整') {
            return None;
        }
    }
    // 避免多段后紧邻另一段无效字母数点导致误吞（如 `a.b` 本就不会进数字段）。
    if seg_count == 2 && !(has_version_prefix(shadow, start) || has_version_suffix(shadow, pos)) {
        return None;
    }
    // 单点纯阿拉伯数字若已有锚点（如 `v2.0`）直接原样保留也等价，统一返回 `parts.join(".")`。
    let out = parts.join(".");
    Some((out, consumed))
}
