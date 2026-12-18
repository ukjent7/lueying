//! 双拼输入方案:两键一音节,展开成规范全拼后交给核心词图。
//!
//! 布局数据取自公开方案表,扩展提供小鹤、自然码、微软、搜狗四套。展开时同时
//! 记录查询串与原始击键的双向位置映射,核心候选的 `spans` 因此仍能按用户
//! 实际敲的键回删与逐段上屏。

use std::collections::HashMap;

use crate::scheme::{Expansion, Scheme, SchemeManifest};
use lueying_dict::syllables;

use super::SchemeId;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    initials: HashMap<char, String>,
    finals: HashMap<char, Vec<String>>,
    zero: HashMap<char, Vec<String>>,
}

impl Layout {
    fn valid(&self) -> bool {
        let valid_part =
            |s: &String| (1..=6).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase());
        self.initials.len() == 3
            && ['v', 'i', 'u']
                .iter()
                .all(|k| self.initials.contains_key(k))
            && self.initials.values().all(valid_part)
            && ('a'..='z').all(|k| self.finals.contains_key(&k))
            && !self.zero.is_empty()
            && self.zero.keys().all(|k| matches!(k, 'a' | 'o' | 'e'))
            && self
                .finals
                .keys()
                .all(|k| k.is_ascii_lowercase() || *k == ';')
            && self
                .finals
                .values()
                .chain(self.zero.values())
                .all(|parts| (1..=16).contains(&parts.len()) && parts.iter().all(valid_part))
    }
}

const LETTERS: [&str; 26] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s",
    "t", "u", "v", "w", "x", "y", "z",
];

/// 一套可用的双拼方案。
pub struct Shuangpin {
    id: SchemeId,
    layout: Layout,
}

impl Shuangpin {
    /// 生产环境只从扩展包读取布局。测试与回放直接使用同一份源文件。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn by_id(id: &str) -> Option<Self> {
        Self::from_package(
            SchemeId::parse(id),
            include_bytes!("../../../../extensions/shuangpin/layouts.json"),
        )
    }

    pub fn from_package(id: SchemeId, bytes: &[u8]) -> Option<Self> {
        if id == SchemeId::Full {
            return None;
        }
        let mut layouts: HashMap<String, Layout> = serde_json::from_slice(bytes).ok()?;
        if layouts.len() != SchemeId::ALL.len() - 1
            || !SchemeId::ALL[1..]
                .iter()
                .all(|scheme| layouts.get(scheme.as_str()).is_some_and(Layout::valid))
        {
            return None;
        }
        Some(Self {
            id,
            layout: layouts.remove(id.as_str())?,
        })
    }

    fn initial(&self, key: char) -> Option<&str> {
        if let Some(value) = self.layout.initials.get(&key) {
            return Some(value);
        }
        if key.is_ascii_lowercase() {
            return Some(LETTERS[(key as u8 - b'a') as usize]);
        }
        None
    }

    fn finals_of(&self, key: char) -> &[String] {
        self.layout
            .finals
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn zero_of(&self, key: char) -> &[String] {
        self.layout.zero.get(&key).map(Vec::as_slice).unwrap_or(&[])
    }

    fn pair(&self, first: char, second: char) -> Option<String> {
        let zero = self.zero_of(first);
        if !zero.is_empty() {
            let literal = format!("{first}{second}");
            if zero.contains(&literal) && syllables::is_syllable(&literal) {
                return Some(literal);
            }
            let finals = self.finals_of(second);
            for final_part in finals {
                if zero.contains(final_part) && syllables::is_syllable(final_part) {
                    return Some(final_part.clone());
                }
            }
            for syllable in zero {
                if finals.iter().any(|part| part == final_of(syllable))
                    && syllables::is_syllable(syllable)
                {
                    return Some(syllable.clone());
                }
            }
            if first == second {
                let single = first.to_string();
                if zero.contains(&single) && syllables::is_syllable(&single) {
                    return Some(single);
                }
            }
        }
        let initial = self.initial(first)?;
        for final_part in self.finals_of(second) {
            let syllable = normalize(&format!("{initial}{final_part}"));
            if syllables::is_syllable(&syllable) {
                return Some(syllable);
            }
        }
        None
    }
}

impl Scheme for Shuangpin {
    fn manifest(&self) -> SchemeManifest {
        SchemeManifest {
            id: self.id.as_str(),
            name: self.id.name(),
            version: env!("CARGO_PKG_VERSION"),
        }
    }

    fn expand(&self, raw: &str) -> Expansion {
        let mut query = String::with_capacity(raw.len() * 2);
        let mut raw_at = vec![0usize];
        let mut segments = Vec::new();
        let mut key_parts = Vec::new();
        let mut at = 0usize;
        while at < raw.len() {
            if raw.as_bytes()[at] == b'\'' {
                at += 1;
                continue;
            }
            let end = raw[at..].find('\'').map_or(raw.len(), |offset| at + offset);
            let segment = &raw[at..end];
            let mut index = 0usize;
            while index < segment.len() {
                let remain = segment.len() - index;
                let raw_start = at + index;
                let (text, width) = if remain == 1 {
                    let key = segment.as_bytes()[index] as char;
                    (
                        self.initial(key)
                            .map_or_else(|| key.to_string(), ToString::to_string),
                        1,
                    )
                } else {
                    let first = segment.as_bytes()[index] as char;
                    let second = segment.as_bytes()[index + 1] as char;
                    (
                        self.pair(first, second)
                            .unwrap_or_else(|| format!("{first}{second}")),
                        2,
                    )
                };
                // 双拼的两键天然是音节边界。查询串保留隔音符,核心音节图就不会
                // 把相邻音节重新切错(如 xian / xi'an);raw_at 同步多一个边界。
                if !key_parts.is_empty() {
                    query.push('\'');
                    raw_at.push(raw_start);
                }
                append(&mut query, &mut raw_at, &text, raw_start, raw_start + width);
                key_parts.push(syllables::canonical(&text).to_string());
                segments.push((raw_start, raw_start + width));
                index += width;
            }
            at = end;
        }
        let raw_to_query = invert(&raw_at, raw.len());
        Expansion {
            query,
            raw_at,
            raw_to_query,
            key: key_parts.join("'"),
            segments,
            filter: None,
            aux_start: None,
        }
    }

    fn segments(&self, raw: &str) -> Vec<(usize, usize)> {
        self.expand(raw).segments
    }

    fn accepts_char(&self, c: char) -> bool {
        c == ';' && self.layout.finals.contains_key(&c)
    }

    fn key_for_spans(&self, raw: &str, spans: &[(usize, usize)]) -> String {
        let expansion = self.expand(raw);
        let mut parts = Vec::new();
        for &(start, end) in spans {
            let query_start = expansion.raw_to_query.get(start).copied().unwrap_or(0);
            let query_end = expansion
                .raw_to_query
                .get(end)
                .copied()
                .unwrap_or(expansion.query.len());
            for part in expansion.query[query_start..query_end].split('\'') {
                if !part.is_empty() {
                    parts.push(syllables::canonical(part).to_string());
                }
            }
        }
        parts.join("'")
    }
}

fn append(query: &mut String, raw_at: &mut Vec<usize>, text: &str, start: usize, end: usize) {
    let length = text.len();
    if length == 0 {
        return;
    }
    query.push_str(text);
    let raw_length = end - start;
    for index in 1..=length {
        raw_at.push(start + index * raw_length / length);
    }
}

fn invert(raw_at: &[usize], raw_len: usize) -> Vec<usize> {
    let mut out = vec![0usize; raw_len + 1];
    let mut query = 0usize;
    for (raw, slot) in out.iter_mut().enumerate() {
        while query < raw_at.len() && raw_at[query] < raw {
            query += 1;
        }
        *slot = query.min(raw_at.len().saturating_sub(1));
    }
    out
}

fn final_of(syllable: &str) -> &str {
    for initial in ["zh", "ch", "sh"] {
        if let Some(rest) = syllable.strip_prefix(initial) {
            return rest;
        }
    }
    if syllable
        .chars()
        .next()
        .is_some_and(|c| "bpmfdtnlgkhjqxrzcsyw".contains(c))
    {
        &syllable[1..]
    } else {
        syllable
    }
}

fn normalize(syllable: &str) -> String {
    if syllable
        .chars()
        .next()
        .is_some_and(|c| matches!(c, 'j' | 'q' | 'x' | 'y'))
    {
        let mut out = syllable.replacen("ve", "ue", 1);
        out = out.replacen("vn", "un", 1);
        out = out.replacen('v', "u", 1);
        out
    } else {
        syllable.to_string()
    }
}

#[cfg(any(test, feature = "bench-api"))]
pub fn build(id: SchemeId) -> Option<Shuangpin> {
    Shuangpin::by_id(id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_layouts_expand_keys_and_preserve_semicolon_support() {
        for (id, keys) in [
            ("xiaohe", "nihc"),
            ("ziranma", "nihk"),
            ("mspy", "nihk"),
            ("sogou", "nihk"),
        ] {
            let layout = Shuangpin::by_id(id).unwrap();
            assert_eq!(layout.expand(keys).query, "ni'hao");
            let semicolon = matches!(id, "mspy" | "sogou");
            assert_eq!(layout.accepts_char(';'), semicolon);
            if semicolon {
                assert_eq!(layout.expand("y;").query, "ying");
            }
        }
    }

    #[test]
    fn reject_partial_or_invalid_layouts_as_a_whole() {
        let mut data: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../extensions/shuangpin/layouts.json"
        ))
        .unwrap();
        data["sogou"]["finals"]["a"] = serde_json::json!(["不合法"]);
        assert!(
            Shuangpin::from_package(SchemeId::Xiaohe, &serde_json::to_vec(&data).unwrap())
                .is_none()
        );
        data.as_object_mut().unwrap().remove("sogou");
        assert!(
            Shuangpin::from_package(SchemeId::Xiaohe, &serde_json::to_vec(&data).unwrap())
                .is_none()
        );
    }
}
