//! 近似候选家族。
//!
//! 蓝图 13.5:同一家族指「规范文字长度相同、读音身份兼容、中文长度至少四字、
//! 汉字序列最多一个位置不同」。家族以首项为锚点逐条归类,不使用无条件传递
//! 闭包,避免 A 与 B 差一字、B 与 C 差一字时把差异很大的 A 和 C 合并。
//!
//! 这里是唯一的家族定义。Phase 0 的 `sentence_summary::near_text_signatures` 已
//! 迁到本模块,`lueying-core` 的会话准入与发布器共用同一份规则。

use std::collections::HashMap;

use crate::candidate::{Candidate, CandidateId, Coverage, Language};

/// 一个汉字。
fn han(ch: char) -> bool {
    matches!(ch,
        '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{2fa1f}'
    )
}

/// 全是汉字且至少 `min` 个字。
#[cfg(test)]
fn all_han(text: &str, min: usize) -> bool {
    let mut count = 0usize;
    for ch in text.chars() {
        if !han(ch) {
            return false;
        }
        count += 1;
    }
    count >= min
}

/// 文本中每个汉字位置的前后缀签名。
///
/// 两个文本只在一个汉字位置不同,就共享该位置的前后缀。调用方通常先把签名
/// 映射到家族编号,再按编号归组;这里只提供稳定的遍历顺序。
pub fn near_text_signatures(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.char_indices()
        .filter(|&(_, ch)| han(ch))
        .map(move |(index, ch)| (&text[..index], &text[index + ch.len_utf8()..]))
}

/// 读法键是否由完整音节组成(排除共享简拼造成的假同音)。
///
/// 单字母音节只可能是 `a`/`e`/`o` 这类零声母;`t'j'd'h` 这种简拼序列不算
/// 读音身份,不能据此把两条不同读法并成一个家族(蓝图 13.5)。
fn full_reading_key(key: &str) -> bool {
    key.split('\'')
        .filter(|part| !part.is_empty())
        .all(|part| part.len() >= 2 || matches!(part, "a" | "e" | "o"))
}

/// 两条候选是否属于同一近似整句家族,以 `anchor` 为家族锚点。
///
/// 只比较整句(覆盖整个输入)且读数身份兼容的候选;三字及以下同音词不进入
/// 全局家族限制(蓝图 13.5 末段)。
pub fn same_family(anchor: &Candidate, candidate: &Candidate) -> bool {
    if anchor.id != CandidateId::UNASSIGNED && anchor.id == candidate.id {
        return true;
    }
    if anchor.language == Language::English || candidate.language == Language::English {
        return false;
    }
    if anchor.coverage.kind != Coverage::Whole || candidate.coverage.kind != Coverage::Whole {
        return false;
    }
    // 读音身份:同一学习键、同一逐音节区间、同一消费音节数。这些检查只读
    // 引用,放在字符解码之前,避免为必然失败的候选分配字符数组。
    let (Some(left_key), Some(right_key)) = (
        anchor.learning.key.as_deref(),
        candidate.learning.key.as_deref(),
    ) else {
        return false;
    };
    if left_key != right_key
        || anchor.split.syllables != candidate.split.syllables
        || anchor.coverage.consumed_units != candidate.coverage.consumed_units
    {
        return false;
    }
    if !full_reading_key(left_key) {
        return false;
    }
    // 无分配地同步遍历两个字符流:同时完成长度、全汉字、至少四字、消费单位
    // 与「恰好一个位置不同」的全部检查,结果与旧版先 collect 再比较完全一致。
    let mut left = anchor.text.chars();
    let mut right = candidate.text.chars();
    let mut chars = 0usize;
    let mut changed = false;
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) => {
                if !han(left) || !han(right) {
                    return false;
                }
                chars += 1;
                if left != right {
                    if changed {
                        return false;
                    }
                    changed = true;
                }
            }
            (None, None) => break,
            _ => return false,
        }
    }
    // 每个音节对应一个汉字,才谈得上「差一个汉字」。
    chars >= 4
        && chars == anchor.coverage.consumed_units
        && chars == candidate.coverage.consumed_units
        && changed
}

/// 候选是否满足整句家族的全部前置条件;满足时返回规范文字长度。
///
/// 这些条件与 [`same_family`] 的非 ID 分支逐一对应,但只遍历一次字符、不分配
/// 字符数组。不满足的候选不可能与任何其他候选组成家族,可直接保留 `(1, 1)`。
fn family_char_len(candidate: &Candidate) -> Option<usize> {
    if candidate.language == Language::English
        || candidate.coverage.kind != Coverage::Whole
        || !candidate
            .learning
            .key
            .as_deref()
            .is_some_and(full_reading_key)
    {
        return None;
    }
    let mut chars = 0usize;
    for ch in candidate.text.chars() {
        if !han(ch) {
            return None;
        }
        chars += 1;
    }
    (chars >= 4 && chars == candidate.coverage.consumed_units).then_some(chars)
}

/// 两个文本是否只差一个字符(且长度相同)。零分配。
fn one_char_apart(left: &str, right: &str) -> bool {
    let mut left = left.chars();
    let mut right = right.chars();
    let mut changed = 0usize;
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) => {
                if left != right {
                    changed += 1;
                    if changed > 1 {
                        return false;
                    }
                }
            }
            (None, None) => return changed == 1,
            _ => return false,
        }
    }
}

/// 家族分桶键:读音键、逐音节区间与规范文字长度。
type FamilyBucketKey<'a> = (&'a str, &'a [(usize, usize)], usize);
/// 家族掩码键:字符位置与该位置前后的文本。
type FamilyMaskKey<'a> = (usize, &'a str, &'a str);

/// 排序键:把 `-0.0` 并入 `+0.0`,其余分数保持数值顺序。
fn score_sort_key(score: f64) -> f64 {
    if score == 0.0 { 0.0 } else { score }
}

/// 按 `(分数降序, id 升序, 池下标升序)` 排序;同分判定用 `total_cmp`。
fn sort_for_rank(order: &mut [usize], scores: &[f64], candidates: &[Candidate]) {
    order.sort_by(|&left, &right| {
        score_sort_key(scores[right])
            .total_cmp(&score_sort_key(scores[left]))
            .then_with(|| candidates[left].id.cmp(&candidates[right].id))
            .then_with(|| left.cmp(&right))
    });
}

/// 对已经排好序的成员,计算「排在自己前面且分数严格更高、或逐位同分且 id
/// 更小」的成员数。
///
/// 排序把绝大多数成员直接放到位;需要修正的只有两种边界:
///
/// * `-0.0` 与 `+0.0` 数值相等但 `total_cmp` 不相等:互相都不算更高;
/// * 重复 ID 且分数逐位相同:不算 `id` 更小。
fn rank_contributions(
    ordered: &[usize],
    scores: &[f64],
    candidates: &[Candidate],
) -> HashMap<usize, u64> {
    let mut result = HashMap::with_capacity(ordered.len());
    let mut key = None;
    let mut by_bits: HashMap<u64, u64> = HashMap::new();
    let mut same_id: HashMap<(u64, CandidateId), u64> = HashMap::new();
    for (position, &index) in ordered.iter().enumerate() {
        let score = scores[index];
        let current = score_sort_key(score);
        if key != Some(current) {
            by_bits.clear();
            same_id.clear();
            key = Some(current);
        }
        let bits = score.to_bits();
        let same_key: u64 = by_bits.values().sum();
        let same_bits = by_bits.get(&bits).copied().unwrap_or(0);
        let same_bits_id = same_id
            .get(&(bits, candidates[index].id))
            .copied()
            .unwrap_or(0);
        // 数值相同的 ±0 互相不算更高;同一 ID 的逐位同分成员也不算 id 更小。
        let not_higher = same_key - same_bits + same_bits_id;
        result.insert(index, position as u64 - not_higher);
        *by_bits.entry(bits).or_default() += 1;
        *same_id.entry((bits, candidates[index].id)).or_default() += 1;
    }
    result
}

/// 整池同族大小与名次,与旧 `FrameStats` 的逐对 `same_family` 语义逐例一致。
///
/// 返回向量的下标就是候选在切片中的位置(即 [`CandidatePool`](crate::CandidatePool)
/// 分配的 `CandidateId::index()`),每项是 `(size, rank)`。
///
/// 复杂度:先用一趟 `O(N)` 预筛掉英文、非整句、短词、简拼、消费单位不符的
/// 候选,再只对可能成族的候选按 `(读音键, 音节区间, 文字长度)` 分桶;桶内按
/// 「位置 + 前后缀」掩码分组。共享同一掩码且在该位置字符不同的两条候选必然
/// 只差这一个字,因此每对候选只在唯一差异位置被看到一次。排序后同掩码组内
/// 只在字符不同的成员之间计数,严格复现原实现的 `legacy_score` 降序、同分按
/// `id` 升序规则。
pub fn compute_family_stats(candidates: &[Candidate]) -> Vec<(u32, u16)> {
    let count = candidates.len();
    let mut size_delta = vec![0u64; count];
    let mut rank_delta = vec![0u64; count];
    let scores: Vec<f64> = candidates
        .iter()
        .map(|candidate| {
            if candidate.legacy_score.is_finite() {
                candidate.legacy_score
            } else {
                f64::NEG_INFINITY
            }
        })
        .collect();

    // 一趟预筛 + 分桶。桶大小 1 时无需任何掩码。
    let mut eligible = vec![false; count];
    let mut char_lens = vec![0usize; count];
    let mut buckets: HashMap<FamilyBucketKey<'_>, Vec<usize>> = HashMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let Some(chars) = family_char_len(candidate) else {
            continue;
        };
        eligible[index] = true;
        char_lens[index] = chars;
        let key = candidate
            .learning
            .key
            .as_deref()
            .expect("family_char_len guarantees a learning key");
        buckets
            .entry((key, candidate.split.syllables.as_slice(), chars))
            .or_default()
            .push(index);
    }

    // 同一桶内每个字符位置的前后缀签名。两个候选只差一个字时,它们恰好在
    // 差异位置共享同一个签名;其它位置的签名因该差异而不同。
    let mut masks: HashMap<FamilyMaskKey<'_>, Vec<(usize, char)>> = HashMap::new();
    for bucket in buckets.values() {
        if bucket.len() < 2 {
            continue;
        }
        for &index in bucket {
            let text = candidates[index].text.as_str();
            for (position, (byte, ch)) in text.char_indices().enumerate() {
                let after = byte + ch.len_utf8();
                masks
                    .entry((position, &text[..byte], &text[after..]))
                    .or_default()
                    .push((index, ch));
            }
        }
    }

    for group in masks.values() {
        if group.len() < 2 {
            continue;
        }
        let mut by_char: HashMap<char, Vec<usize>> = HashMap::new();
        for &(index, ch) in group {
            by_char.entry(ch).or_default().push(index);
        }
        // 同掩码但字符不同的成员才互为家族;同字符意味着文本完全相同。
        for members in by_char.values() {
            let different_char = (group.len() - members.len()) as u64;
            for &index in members {
                size_delta[index] += different_char;
            }
        }
        // 名次严格按原条件:分数更高,或分数逐位相同且 id 更小。先在全组
        // 按该次序排序算出「所有排在前面的成员」,再对同字符子组做同样计算,
        // 两者之差就是字符不同的家族成员名次增量。`-0.0` / `+0.0` 与重复 ID
        // 在这里单独修正,保证与逐对 `total_cmp` 语义逐例一致。
        let mut ordered: Vec<usize> = group.iter().map(|&(index, _)| index).collect();
        sort_for_rank(&mut ordered, &scores, candidates);
        let rank_all = rank_contributions(&ordered, &scores, candidates);
        for members in by_char.values() {
            if members.len() < 2 {
                for &index in members {
                    rank_delta[index] += rank_all[&index];
                }
                continue;
            }
            let mut subset = members.clone();
            sort_for_rank(&mut subset, &scores, candidates);
            let rank_same = rank_contributions(&subset, &scores, candidates);
            for &index in members {
                rank_delta[index] += rank_all[&index] - rank_same[&index];
            }
        }
    }

    // `same_family` 对同一个非占位 ID 无条件返回 true。正常候选池的 ID 唯一,
    // 这里仍对重复 ID 做精确补齐,保证公开函数在任意切片上与旧逐对语义一致。
    let mut by_id: HashMap<CandidateId, Vec<usize>> = HashMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if candidate.id != CandidateId::UNASSIGNED {
            by_id.entry(candidate.id).or_default().push(index);
        }
    }
    for group in by_id.values() {
        if group.len() < 2 {
            continue;
        }
        for &index in group {
            for &other_index in group {
                if index == other_index {
                    continue;
                }
                let anchor = &candidates[index];
                let other = &candidates[other_index];
                if anchor.language == Language::English
                    || other.language == Language::English
                    || anchor.coverage.kind != Coverage::Whole
                    || other.coverage.kind != Coverage::Whole
                {
                    continue;
                }
                let counted_by_mask = eligible[index]
                    && eligible[other_index]
                    && char_lens[index] == char_lens[other_index]
                    && anchor.learning.key.as_deref() == other.learning.key.as_deref()
                    && anchor.split.syllables == other.split.syllables
                    && one_char_apart(&anchor.text, &other.text);
                if counted_by_mask {
                    continue;
                }
                size_delta[index] += 1;
                if scores[other_index] > scores[index]
                    || (scores[other_index].total_cmp(&scores[index]).is_eq()
                        && other.id < anchor.id)
                {
                    rank_delta[index] += 1;
                }
            }
        }
    }

    size_delta
        .into_iter()
        .zip(rank_delta)
        .map(|(size, rank)| {
            let size = size.min(u64::from(u32::MAX) - 1) as u32 + 1;
            let rank = rank.min(u64::from(u16::MAX) - 1) as u16 + 1;
            (size, rank)
        })
        .collect()
}

/// 家族判定用的候选精确身份:池内序号 + 规范文字 + 消费跨度 + 读音键。
///
/// 家族预算的只读追踪必须按精确身份索引,不能只按文字:同一文字可能有补全、
/// 前缀与整句三种消费跨度,按文字归因会把它们错误合并成一条。
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FamilyIdentity {
    /// 当前池版本内的序号。
    pub id: CandidateId,
    /// 规范展示文字。
    pub text: String,
    /// 原始击键上的消费终点。
    pub raw_end: usize,
    /// 消费的音节数。
    pub consumed_units: usize,
    /// 学习键(规范化读音串);没有读音时为空。
    pub reading_key: Option<String>,
}

impl FamilyIdentity {
    /// 从候选取只读身份。只克隆文字与读音键,不改候选。
    pub fn of(candidate: &Candidate) -> Self {
        Self {
            id: candidate.id,
            text: candidate.text.clone(),
            raw_end: candidate.coverage.raw_end,
            consumed_units: candidate.coverage.consumed_units,
            reading_key: candidate.learning.key.clone(),
        }
    }

    /// 文字与消费跨度是否一致(忽略池内序号)。
    ///
    /// 发布器的文字去重按文字占位;追踪靠这个方法区分「同文异消费」。
    pub fn same_shape(&self, other: &Self) -> bool {
        self.text == other.text
            && self.raw_end == other.raw_end
            && self.consumed_units == other.consumed_units
    }
}

/// 一次家族预算判定。与 `crate::publish::PublishTraceRecord::family` 对齐。
///
/// 只记录发布器已经做过的判定:锚点是家族里第一条入选的候选,`selected` 是
/// 判定时该家族已占用的名额(不含本条),`cap` 是本次生效的上限。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyBudgetCheck {
    /// 家族锚点的精确身份。
    pub anchor: FamilyIdentity,
    /// 判定时该家族已占用的名额(含锚点、不含本条)。
    pub selected: usize,
    /// 本次生效的家族上限。
    pub cap: usize,
    /// 本条是否让入(只有让入的候选才继续竞争整句预算)。
    pub admitted: bool,
}

impl FamilyBudgetCheck {
    /// 判定是否越界(越界即被家族预算隐藏)。
    pub fn is_full(&self) -> bool {
        !self.admitted && self.selected >= self.cap
    }
}

/// 一个近似家族的只读归档。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyGroup {
    /// 锚点在候选切片里的位置。
    pub anchor_index: usize,
    /// 锚点的精确身份。
    pub anchor: FamilyIdentity,
    /// 家族成员(不含锚点),按输入顺序。
    pub members: Vec<FamilyIdentity>,
}

impl FamilyGroup {
    /// 家族总条数(锚点 + 成员)。
    pub fn len(&self) -> usize {
        self.members.len() + 1
    }

    /// 恒为 false:每个家族至少有一条锚点。
    pub fn is_empty(&self) -> bool {
        false
    }

    /// 身份是否属于本家族。
    pub fn contains(&self, identity: &FamilyIdentity) -> bool {
        self.anchor == *identity || self.members.iter().any(|member| member == identity)
    }
}

/// 只读家族账本:按召回顺序把整句候选归档到家族锚点。
///
/// 与 `compute_family_stats` 共用同一份 `same_family` 定义,但只做诊断归档:
/// 不改变任何候选,不参与发布决策,只在追踪开启时构建。锚点是家族里第一条
/// 满足整句条件的候选,后续成员一律以它为锚点判定,不做无条件传递闭包。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FamilyLedger {
    groups: Vec<FamilyGroup>,
}

impl FamilyLedger {
    /// 扫描候选切片建立账本。只读:不写回候选。
    pub fn collect(candidates: &[Candidate]) -> Self {
        let mut groups: Vec<FamilyGroup> = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            // 与发布器共用同一份前置条件;英文、短词、非整句、简拼一律不成族。
            if family_char_len(candidate).is_none() {
                continue;
            }
            let identity = FamilyIdentity::of(candidate);
            let mut placed = false;
            for group in groups.iter_mut() {
                let anchor = &candidates[group.anchor_index];
                if same_family(anchor, candidate) {
                    group.members.push(identity.clone());
                    placed = true;
                    break;
                }
            }
            if !placed {
                groups.push(FamilyGroup {
                    anchor_index: index,
                    anchor: identity,
                    members: Vec::new(),
                });
            }
        }
        Self { groups }
    }

    /// 全部家族,按锚点的输入顺序。
    pub fn groups(&self) -> &[FamilyGroup] {
        &self.groups
    }

    /// 家族条数。
    pub fn len(&self) -> usize {
        self.groups.len()
    }

    /// 是否有任何家族。
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// 按精确身份找家族;同文异消费不会互相命中。
    pub fn group_of(&self, identity: &FamilyIdentity) -> Option<&FamilyGroup> {
        self.groups.iter().find(|group| group.contains(identity))
    }

    /// 全部成员身份(含锚点),按输入顺序。
    pub fn identities(&self) -> impl Iterator<Item = &FamilyIdentity> {
        self.groups
            .iter()
            .flat_map(|group| std::iter::once(&group.anchor).chain(group.members.iter()))
    }

    /// 只保留真正成族的家族(至少两条),与家族预算相关的那部分。
    pub fn multi_member(&self) -> impl Iterator<Item = &FamilyGroup> {
        self.groups.iter().filter(|group| !group.members.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputCoverage, Learning, Reading, ReadingKind, Source, Split};

    fn sentence(text: &str, key: &str) -> Candidate {
        let mut candidate = Candidate::new(text, Source::Composition);
        candidate.coverage = InputCoverage::whole(text.len(), text.len(), text.chars().count());
        candidate.reading = Reading {
            kind: ReadingKind::FullPinyin,
            exact: true,
            ..Reading::default()
        };
        candidate.split = Split {
            words: vec![text.to_string()],
            syllables: vec![(0, 3); text.chars().count()],
        };
        candidate.learning = Learning {
            key: Some(key.to_string()),
            ..Learning::default()
        };
        candidate
    }

    #[test]
    fn one_changed_han_character_shares_a_family() {
        let left = sentence("他家电话是多少啊", "ta'jia'dian'hua'shi'duo'shao'a");
        let right = sentence("她家电话是多少啊", "ta'jia'dian'hua'shi'duo'shao'a");
        assert!(same_family(&left, &right));
    }

    #[test]
    fn abbreviations_do_not_prove_homophones() {
        let left = sentence("他家电话是多少啊", "t'j'd'h's'd's'a");
        let right = sentence("她家电话是多少啊", "t'j'd'h's'd's'a");
        assert!(!same_family(&left, &right));
    }

    #[test]
    fn three_char_words_are_not_globally_limited() {
        let left = sentence("怎么办", "zen'me'ban");
        let right = sentence("怎么版", "zen'me'ban");
        assert!(!same_family(&left, &right));
    }

    #[test]
    fn different_reading_keys_never_share_a_family() {
        let left = sentence("他家电话是多少啊", "ta'jia'dian'hua'shi'duo'shao'a");
        let right = sentence("她家电话是多少啊", "da'jia'dian'hua'shi'duo'shao'a");
        assert!(!same_family(&left, &right));
    }

    fn scored_sentence(text: &str, key: &str, score: f64) -> Candidate {
        let mut candidate = sentence(text, key);
        candidate.legacy_score = score;
        candidate
    }

    /// 旧实现的逐字直译,作为本模块优化后的独立参照。
    fn reference_same_family(anchor: &Candidate, candidate: &Candidate) -> bool {
        if anchor.id != CandidateId::UNASSIGNED && anchor.id == candidate.id {
            return true;
        }
        if anchor.language == Language::English || candidate.language == Language::English {
            return false;
        }
        if anchor.coverage.kind != Coverage::Whole || candidate.coverage.kind != Coverage::Whole {
            return false;
        }
        let left: Vec<char> = anchor.text.chars().collect();
        let right: Vec<char> = candidate.text.chars().collect();
        if left.len() != right.len() || !all_han(&anchor.text, 4) || !all_han(&candidate.text, 4) {
            return false;
        }
        let (Some(left_key), Some(right_key)) = (
            anchor.learning.key.as_deref(),
            candidate.learning.key.as_deref(),
        ) else {
            return false;
        };
        if left_key != right_key
            || anchor.split.syllables != candidate.split.syllables
            || anchor.coverage.consumed_units != candidate.coverage.consumed_units
        {
            return false;
        }
        if !full_reading_key(left_key) {
            return false;
        }
        let chars = left.len();
        if chars != anchor.coverage.consumed_units || chars != candidate.coverage.consumed_units {
            return false;
        }
        let mut changed = false;
        for (left, right) in left.iter().zip(&right) {
            if left != right {
                if changed || !han(*left) || !han(*right) {
                    return false;
                }
                changed = true;
            }
        }
        changed
    }

    fn in_same_family(anchor: &Candidate, other: &Candidate) -> bool {
        anchor.language != Language::English
            && other.language != Language::English
            && anchor.coverage.kind == Coverage::Whole
            && other.coverage.kind == Coverage::Whole
            && reference_same_family(anchor, other)
    }

    /// 旧 `FrameStats::families` 的朴素 O(N²) 参照实现。
    fn naive_family_stats(candidates: &[Candidate]) -> Vec<(u32, u16)> {
        let mut families = vec![(1u32, 1u16); candidates.len()];
        for (index, anchor) in candidates.iter().enumerate() {
            let mut size = 1u32;
            let mut rank = 1u16;
            let anchor_score = if anchor.legacy_score.is_finite() {
                anchor.legacy_score
            } else {
                f64::NEG_INFINITY
            };
            for (other_index, other) in candidates.iter().enumerate() {
                if index == other_index || !in_same_family(anchor, other) {
                    continue;
                }
                size = size.saturating_add(1);
                let other_score = if other.legacy_score.is_finite() {
                    other.legacy_score
                } else {
                    f64::NEG_INFINITY
                };
                if other_score > anchor_score
                    || (other_score.total_cmp(&anchor_score).is_eq() && other.id < anchor.id)
                {
                    rank = rank.saturating_add(1);
                }
            }
            families[index] = (size, rank);
        }
        families
    }

    /// 混合池:英文、前缀、三字短词、简拼、消费单位不符、同文本重复、同分、
    /// NaN/±inf、多个 4～8 字同音桶,以及一个 64 条差一字的超大桶。
    fn mixed_candidates() -> Vec<Candidate> {
        const KEY_A: &str = "ta'jia'de'dian'hua'shi'duo'shao";
        let mut candidates = vec![
            scored_sentence("他家的电话是多少", KEY_A, 2.0),
            scored_sentence("她家的电话是多少", KEY_A, 2.0),
            scored_sentence("他家的电话是多啊", KEY_A, 1.5),
            // 同文本、不同 ID:不是家族。
            scored_sentence("他家的电话是多少", KEY_A, 1.0),
        ];
        // 文本只差一字,但消费单位不是字符数:旧实现明确排除。
        let mut consumed_mismatch = scored_sentence("他家的电话是多呀", KEY_A, 4.0);
        consumed_mismatch.coverage.consumed_units = consumed_mismatch.text.chars().count() - 1;
        candidates.push(consumed_mismatch);
        // 文本只差一字,但逐音节区间不同:落在不同桶。
        let mut split_mismatch = scored_sentence("他家的电话是多哈", KEY_A, 4.0);
        split_mismatch.split.syllables = vec![(0, 4); split_mismatch.text.chars().count()];
        candidates.push(split_mismatch);
        // 简拼不构成读音身份。
        candidates.push(scored_sentence("她家的电话是多少", "t'j'd'd'h's'd's", 9.0));
        // 三字短词不进全局家族。
        candidates.push(scored_sentence("怎么办", "zen'me'ban", 3.0));
        candidates.push(scored_sentence("怎么版", "zen'me'ban", 2.0));
        // 非整句覆盖。
        let mut prefix = scored_sentence("他家的电话是多少", KEY_A, 0.5);
        prefix.coverage.kind = Coverage::Prefix;
        candidates.push(prefix);
        // 英文永远不进入中文近似家族。
        let mut english = Candidate::new("hello", Source::EnglishDictionary);
        english.coverage = InputCoverage::whole(5, 5, 1);
        candidates.push(english);
        // 另一个 6 字桶:两条差一字;第三条与第一条差一字、与第二条差两字。
        const KEY_B: &str = "jin'tian'tian'qi'zhen'hao";
        candidates.push(scored_sentence("今天天气真好", KEY_B, 0.0));
        candidates.push(scored_sentence("今田天气真好", KEY_B, f64::NAN));
        candidates.push(scored_sentence("今天天气真美", KEY_B, f64::NEG_INFINITY));
        // 7 字桶:四条共享同一差异位置,覆盖 NaN/±inf 与同分。
        const KEY_C: &str = "wo'men'yi'qi'qu'gong'yuan";
        candidates.push(scored_sentence("我们一起去公园", KEY_C, 3.0));
        candidates.push(scored_sentence("我们一起去公圆", KEY_C, f64::NAN));
        candidates.push(scored_sentence("我们一起去公苑", KEY_C, f64::INFINITY));
        candidates.push(scored_sentence("我们一起去公远", KEY_C, f64::NEG_INFINITY));
        // 64 条只差中间一个字的大桶;分数含并列与全部非有限值。
        const KEY_BIG: &str = "wo'men'qu'qi'qu'gong'yuan'wan";
        let han = |offset: u32| char::from_u32(0x4e00 + offset).expect("CJK character");
        for index in 0..64u32 {
            let ch = han(index);
            let text = format!("我们{ch}起去公园玩");
            let score = match index % 11 {
                0 => f64::NAN,
                1 => f64::INFINITY,
                2 => f64::NEG_INFINITY,
                3 => -0.0,
                4 => 0.0,
                _ => f64::from(index % 5) * 0.5,
            };
            candidates.push(scored_sentence(&text, KEY_BIG, score));
        }
        candidates
    }

    #[test]
    fn same_family_matches_the_original_predicate_on_a_mixed_pool() {
        let pool =
            crate::CandidatePool::with_candidates(crate::PoolRevision(1), mixed_candidates());
        for anchor in pool.candidates() {
            for candidate in pool.candidates() {
                assert_eq!(
                    same_family(anchor, candidate),
                    reference_same_family(anchor, candidate),
                    "{} vs {}",
                    anchor.text,
                    candidate.text
                );
            }
        }
    }

    #[test]
    fn compute_family_stats_matches_the_pairwise_reference_on_a_mixed_pool() {
        let pool =
            crate::CandidatePool::with_candidates(crate::PoolRevision(1), mixed_candidates());
        let expected = naive_family_stats(pool.candidates());
        let actual = compute_family_stats(pool.candidates());
        assert_eq!(actual, expected);
        // 64 条超大桶的每条候选都必须看到另外 63 条家族成员。
        let big_start = pool.len() - 64;
        for (offset, &(size, _)) in actual.iter().skip(big_start).enumerate() {
            assert_eq!(size, 64, "big bucket size at {}", big_start + offset);
        }
    }

    #[test]
    fn compute_family_stats_matches_reference_with_duplicate_ids() {
        const KEY: &str = "ta'jia'de'dian'hua'shi'duo'shao";
        let mut anchor = scored_sentence("他家的电话是多少", KEY, 2.0);
        let mut sibling = scored_sentence("她家的电话是多少", KEY, 1.0);
        let mut same_text = scored_sentence("他家的电话是多少", KEY, 3.0);
        // 同一 ID、逐位同分、不同字符:双方都不该给对方加名次。
        let mut tied = scored_sentence("他家的电话是多嗯", KEY, 2.0);
        // 同一 ID 的 -0.0 / +0.0 互不算更高。
        let mut positive_zero = scored_sentence("他家的电话是多哦", KEY, 0.0);
        let mut negative_zero = scored_sentence("他家的电话是多呃", KEY, -0.0);
        let mut english = Candidate::new("hello", Source::EnglishDictionary);
        english.coverage = InputCoverage::whole(5, 5, 1);
        let mut other = scored_sentence("他家的电话是多啊", KEY, 0.0);
        anchor.id = CandidateId(7);
        sibling.id = CandidateId(7);
        same_text.id = CandidateId(7);
        tied.id = CandidateId(7);
        positive_zero.id = CandidateId(7);
        negative_zero.id = CandidateId(7);
        english.id = CandidateId(7);
        other.id = CandidateId(8);
        let candidates = vec![
            anchor,
            sibling,
            same_text,
            tied,
            positive_zero,
            negative_zero,
            english,
            other,
        ];
        assert_eq!(
            compute_family_stats(&candidates),
            naive_family_stats(&candidates)
        );
    }

    #[test]
    fn signatures_cover_every_han_position_in_order() {
        let signatures: Vec<_> = near_text_signatures("他家电话").collect();
        assert_eq!(
            signatures,
            [
                ("", "家电话"),
                ("他", "电话"),
                ("他家", "话"),
                ("他家电", "")
            ]
        );
    }
    /// 家族账本与逐对 `same_family` 完全一致:成员都真的同族,条数与朴素计数相同。
    #[test]
    fn family_ledger_groups_match_the_pairwise_predicate() {
        let candidates = mixed_candidates();
        let ledger = FamilyLedger::collect(&candidates);
        assert!(!ledger.is_empty(), "混合池必须至少有一个家族");
        let mut grouped = 0usize;
        for group in ledger.groups() {
            let anchor = &candidates[group.anchor_index];
            assert_eq!(group.anchor, FamilyIdentity::of(anchor));
            for member in &group.members {
                let candidate = candidates
                    .iter()
                    .find(|candidate| FamilyIdentity::of(candidate) == *member)
                    .expect("成员身份必须来自输入切片");
                assert!(
                    same_family(anchor, candidate),
                    "账本成员必须真的同族: {} vs {}",
                    anchor.text,
                    candidate.text
                );
                grouped += 1;
            }
        }
        // 独立参照:用旧版逐对判定重写「锚点优先」的贪心归档,不复用账本逻辑。
        fn eligible(candidate: &Candidate) -> bool {
            candidate.language != Language::English
                && candidate.coverage.kind == Coverage::Whole
                && candidate
                    .learning
                    .key
                    .as_deref()
                    .is_some_and(full_reading_key)
                && all_han(&candidate.text, 4)
                && candidate.text.chars().count() == candidate.coverage.consumed_units
        }
        let mut anchors: Vec<usize> = Vec::new();
        let mut expected: Vec<Vec<usize>> = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            if !eligible(candidate) {
                continue;
            }
            let mut placed = false;
            for (slot, &anchor_index) in anchors.iter().enumerate() {
                if reference_same_family(&candidates[anchor_index], candidate) {
                    expected[slot].push(index);
                    placed = true;
                    break;
                }
            }
            if !placed {
                anchors.push(index);
                expected.push(Vec::new());
            }
        }
        let actual: Vec<Vec<usize>> = ledger
            .groups()
            .iter()
            .map(|group| {
                group
                    .members
                    .iter()
                    .map(|member| {
                        candidates
                            .iter()
                            .position(|candidate| FamilyIdentity::of(candidate) == *member)
                            .expect("成员身份必须来自输入切片")
                    })
                    .collect()
            })
            .collect();
        let actual_anchors: Vec<usize> = ledger
            .groups()
            .iter()
            .map(|group| group.anchor_index)
            .collect();
        assert_eq!(actual_anchors, anchors, "锚点选择必须与逐对参照一致");
        assert_eq!(actual, expected, "家族成员必须与逐对参照一致");
        assert_eq!(
            grouped,
            expected.iter().map(Vec::len).sum::<usize>(),
            "账本成员数必须等于参照"
        );
    }

    /// 同文异消费:文字相同、消费跨度不同的两条候选不会互相命中家族。
    #[test]
    fn family_identity_keeps_same_text_with_different_spans_apart() {
        let mut left = sentence("他家的电话是多少", "ta'jia'de'dian'hua'shi'duo'shao");
        let mut right = left.clone();
        left.coverage.raw_end = 42;
        right.coverage.raw_end = 24;
        let left = FamilyIdentity::of(&left);
        let right = FamilyIdentity::of(&right);
        assert_eq!(left.text, right.text);
        assert!(!left.same_shape(&right), "同文异消费不能被当成同一身份");
        assert_ne!(left, right);
        // 消费跨度一致的同一身份才相等。
        assert!(left.same_shape(&left.clone()));
    }

    /// 家族预算判定记录锚点身份、已用名额与上限。
    #[test]
    fn family_budget_check_exposes_anchor_and_capacity() {
        let candidates = vec![
            sentence("今天天气真好", "jin'tian'tian'qi'zhen'hao"),
            sentence("今田天气真好", "jin'tian'tian'qi'zhen'hao"),
            sentence("今天天气真美", "jin'tian'tian'qi'zhen'hao"),
        ];
        let ledger = FamilyLedger::collect(&candidates);
        let group = ledger.multi_member().next().expect("三条同族候选必须成族");
        assert_eq!(group.len(), 3);
        let check = FamilyBudgetCheck {
            anchor: group.anchor.clone(),
            selected: 2,
            cap: 2,
            admitted: false,
        };
        assert!(check.is_full());
        assert!(ledger.group_of(&group.anchor).is_some());
        let unknown = FamilyIdentity {
            id: CandidateId(99),
            ..group.anchor.clone()
        };
        assert!(
            ledger.group_of(&unknown).is_none(),
            "身份不同的候选不得命中家族"
        );
        assert_eq!(ledger.identities().count(), 3);
    }
}
