//! 多语种（中 / 日 / 韩 / 英）叠字与拟声拟态保护词表加载与 O(1) 分桶匹配。
//!
//! - 内置通过 `include_str!("../../disfluency-rules.toml")` 嵌入，exe 同级同名文件存在则优先覆盖。
//! - 区分 strong（固有叠词 / 拟声拟态词，无停顿和轻微停顿下均保护）与
//!   weak（可叠用动词 / 强调词，仅无停顿且无口水词桥接时保护）。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde::Deserialize;

const BUILTIN_RULES: &str = include_str!("../../disfluency-rules.toml");

#[derive(Debug, Default, Deserialize)]
struct RuleFile {
    #[serde(default)]
    zh: ZhSection,
    #[serde(default)]
    ja: ListSection,
    #[serde(default)]
    ko: ListSection,
    #[serde(default)]
    en: EnSection,
}

#[derive(Debug, Default, Deserialize)]
struct ZhSection {
    #[serde(default)]
    aa_strong: Vec<String>,
    #[serde(default)]
    aab_strong: Vec<String>,
    #[serde(default)]
    abb_strong: Vec<String>,
    #[serde(default)]
    aabb_strong: Vec<String>,
    #[serde(default)]
    abab_weak: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ListSection {
    #[serde(default)]
    strong: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EnSection {
    #[serde(default)]
    double_strong: Vec<String>,
    #[serde(default)]
    double_weak: Vec<String>,
}

pub(super) struct CompiledLexicon {
    cjk_strong_buckets: HashMap<char, Vec<Vec<char>>>,
    ko_strong_buckets: HashMap<char, Vec<Vec<char>>>,
    zh_abab_weak: HashSet<Vec<char>>,
    en_double_strong: HashSet<String>,
    en_double_weak: HashSet<String>,
}

fn push_buckets<'a>(
    buckets: &mut HashMap<char, Vec<Vec<char>>>,
    words: impl Iterator<Item = &'a str>,
) {
    for w in words {
        let chars: Vec<char> = w.chars().collect();
        if let Some(&first) = chars.first() {
            buckets.entry(first).or_default().push(chars);
        }
    }
}

fn finalize_buckets(buckets: &mut HashMap<char, Vec<Vec<char>>>) {
    for bucket in buckets.values_mut() {
        bucket.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        bucket.dedup();
    }
}

impl CompiledLexicon {
    fn from_file(file: RuleFile) -> Self {
        let mut cjk_strong_buckets: HashMap<char, Vec<Vec<char>>> = HashMap::new();
        push_buckets(
            &mut cjk_strong_buckets,
            file.zh
                .aa_strong
                .iter()
                .chain(file.zh.aab_strong.iter())
                .chain(file.zh.abb_strong.iter())
                .chain(file.zh.aabb_strong.iter())
                .chain(file.ja.strong.iter())
                .map(|s| s.as_str()),
        );
        finalize_buckets(&mut cjk_strong_buckets);

        let mut ko_strong_buckets: HashMap<char, Vec<Vec<char>>> = HashMap::new();
        push_buckets(
            &mut ko_strong_buckets,
            file.ko.strong.iter().map(|s| s.as_str()),
        );
        finalize_buckets(&mut ko_strong_buckets);

        let zh_abab_weak: HashSet<Vec<char>> = file
            .zh
            .abab_weak
            .into_iter()
            .map(|s| s.chars().collect::<Vec<char>>())
            .filter(|v| !v.is_empty())
            .collect();

        let en_double_strong: HashSet<String> = file
            .en
            .double_strong
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let en_double_weak: HashSet<String> = file
            .en
            .double_weak
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        Self {
            cjk_strong_buckets,
            ko_strong_buckets,
            zh_abab_weak,
            en_double_strong,
            en_double_weak,
        }
    }

    /// 标记文本中被 ZH/JA/KO 强保护叠词 / 拟声拟态词覆盖的所有字符下标。
    /// 例如 `我我金灿灿的` → `[false, false, true, true, true, false]`：
    /// `我我` 正常折叠，`灿灿` 因落在 `金灿灿` 词内而受强保护。
    pub(super) fn mark_strong_char_mask(&self, chars: &[char], out: &mut Vec<bool>) {
        let n = chars.len();
        if out.len() < n {
            out.resize(n, false);
        } else {
            out.truncate(n);
        }
        out.fill(false);

        let mut i = 0usize;
        while i < n {
            let c = chars[i];
            let buckets = if super::is_hangul_char(c) {
                &self.ko_strong_buckets
            } else if super::is_cjk_char(c) {
                &self.cjk_strong_buckets
            } else {
                i += 1;
                continue;
            };
            if let Some(bucket) = buckets.get(&c) {
                let rem = n - i;
                for w in bucket {
                    let wl = w.len();
                    if wl <= rem && &chars[i..i + wl] == w.as_slice() {
                        for m in &mut out[i..i + wl] {
                            *m = true;
                        }
                        break;
                    }
                }
            }
            i += 1;
        }
    }

    #[inline]
    pub(super) fn is_zh_abab_weak(&self, chars: &[char], start: usize, len: usize) -> bool {
        self.zh_abab_weak.contains(&chars[start..start + len])
    }

    #[inline]
    pub(super) fn is_ko_strong_pair(
        &self,
        chars: &[char],
        a_start: usize,
        a_end: usize,
        b_start: usize,
        b_end: usize,
    ) -> bool {
        let first = chars[a_start];
        let Some(bucket) = self.ko_strong_buckets.get(&first) else {
            return false;
        };
        let total = (a_end - a_start) + (b_end - b_start);
        bucket.iter().any(|w| {
            w.len() == total
                && w.iter()
                    .eq(chars[a_start..a_end].iter().chain(&chars[b_start..b_end]))
        })
    }

    #[inline]
    fn contains_ascii_ci(set: &HashSet<String>, chars: &[char], start: usize, end: usize) -> bool {
        let len = end - start;
        if len == 0 || len > 32 {
            return false;
        }
        let mut buf = [0u8; 32];
        for (idx, &c) in chars[start..end].iter().enumerate() {
            if !c.is_ascii() {
                return false;
            }
            buf[idx] = (c as u8).to_ascii_lowercase();
        }
        // SAFETY: every byte pushed above is ASCII (<= 0x7F), so buf[..len] is valid UTF-8.
        let word = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        set.contains(word)
    }

    #[inline]
    pub(super) fn is_en_double_strong(&self, chars: &[char], start: usize, end: usize) -> bool {
        Self::contains_ascii_ci(&self.en_double_strong, chars, start, end)
    }

    #[inline]
    pub(super) fn is_en_double_weak(&self, chars: &[char], start: usize, end: usize) -> bool {
        Self::contains_ascii_ci(&self.en_double_weak, chars, start, end)
    }
}

static LEXICON: OnceLock<CompiledLexicon> = OnceLock::new();

fn load_lexicon() -> CompiledLexicon {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let path = dir.join("disfluency-rules.toml");
            if let Ok(content) = std::fs::read_to_string(&path) {
                match toml::from_str::<RuleFile>(&content) {
                    Ok(r) => {
                        return CompiledLexicon::from_file(r);
                    }
                    Err(_) => {
                        // Fall back to builtin compiled lexicon.
                    }
                }
            }
        }
    }
    match toml::from_str::<RuleFile>(BUILTIN_RULES) {
        Ok(r) => CompiledLexicon::from_file(r),
        Err(_) => CompiledLexicon::from_file(RuleFile::default()),
    }
}

pub(super) fn lexicon() -> &'static CompiledLexicon {
    LEXICON.get_or_init(load_lexicon)
}
