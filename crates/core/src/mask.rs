//! 诊断用的整词屏蔽视图。
//!
//! 只在 `Engine` 上显式设置后才生效:词图节点枚举、直接整词查询、末音节补全
//! 与用户命中的同一词形都按「不存在」处理,用来做整词缺失反事实。磁盘词典与
//! 用户词库都不被修改;清掉视图后立即恢复原行为。生产路径默认没有这份视图。

use std::collections::HashSet;

/// 一组被隐藏的词形。
#[derive(Clone, Debug, Default)]
pub struct WordMask {
    words: HashSet<String>,
}

impl WordMask {
    /// 从词形构造;空串会被忽略。
    pub fn new<I, S>(words: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            words: words
                .into_iter()
                .map(|word| word.as_ref().to_string())
                .filter(|word| !word.is_empty())
                .collect(),
        }
    }

    /// 这个词形是否被隐藏。
    pub fn contains(&self, word: &str) -> bool {
        self.words.contains(word)
    }

    /// 没有任何词形。
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// 被隐藏的词形,顺序稳定。
    pub fn words(&self) -> impl Iterator<Item = &str> {
        let mut words: Vec<&str> = self.words.iter().map(String::as_str).collect();
        words.sort_unstable();
        words.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_strings_are_ignored_and_lookup_is_exact() {
        let mask = WordMask::new(["怎么办", "", "好爽"]);
        assert!(mask.contains("怎么办"));
        assert!(mask.contains("好爽"));
        assert!(!mask.contains("怎么"));
        assert!(!mask.is_empty());
        assert_eq!(mask.words().collect::<Vec<_>>(), ["好爽", "怎么办"]);
    }
}
