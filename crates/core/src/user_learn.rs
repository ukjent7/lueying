//! 用户词库的学习与打分:词记忆(选中、误选、跳过)、词序记忆与联想。
//!
//! 类型与常量在 `user.rs`,这里是子模块,可以直接访问私有字段。

use super::*;
use lueying_memory::provenance::Contribution;

enum WordOrigin {
    Standalone,
    Fragment(Option<[char; 2]>),
}

/// 纠正证据的半衰期:六周。纠正不是永久标签,久不确认就退回普通曝光。
pub(crate) const DEFAULT_CORRECTION_HALF_LIFE: f64 = 42.0;

/// 词序加分:每个有效层级的对数权重与上限,沿用旧设计的分数尺度。
const TRANSITION_BONUS_STEP: f64 = 0.2;
pub(crate) const TRANSITION_BONUS_MAX: f64 = 1.2;

/// 一条词序记忆的加分;与 [`UserDict::transition_bonus`] 同一口径。
pub(crate) fn transition_step_gain(level: f64) -> f64 {
    (1.0 + level).ln() * TRANSITION_BONUS_STEP
}

fn multi_char(word: &str) -> bool {
    word.chars().nth(1).is_some()
}

impl UserDict {
    pub fn new() -> Self {
        Self {
            correction_half_life: DEFAULT_CORRECTION_HALF_LIFE,
            ..Self::default()
        }
    }

    /// 内容修订号;只增不减。
    pub fn revision(&self) -> u64 {
        self.rev
    }

    /// 用户词库内容发生变化:所有写入路径共用一次版本号推进。
    pub(crate) fn touch(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    fn entry(&self, key: &str, word: &str) -> Option<&WordEntry> {
        self.words.get(key)?.iter().find(|e| e.word == word)
    }

    fn entry_mut(&mut self, key: &str, word: &str) -> Option<&mut WordEntry> {
        self.words.get_mut(key)?.iter_mut().find(|e| e.word == word)
    }

    /// 负反馈执行前的可逆状态:使用次数、纠正证据与误选时刻。
    pub(crate) fn negative_state(&self, key: &str, word: &str) -> Option<(u32, u32, Option<u64>)> {
        self.entry(key, word)
            .map(|entry| (entry.memory.uses, entry.corrected.count, entry.miss))
    }

    /// 同键下 `word` 的有效层级(见 `Memory::level`);没有记录为 0。
    pub fn level(&self, key: &str, word: &str) -> f64 {
        self.entry(key, word)
            .map_or(0.0, |e| self.entry_level(e, now()))
    }

    pub(crate) fn entry_level(&self, entry: &WordEntry, now: u64) -> f64 {
        entry.level(now, self.correction_half_life)
    }

    /// 同键下的词是否已达到首位门槛(与词库首位保护同一标准)。
    pub fn promoted(&self, key: &str, word: &str) -> bool {
        self.level(key, word) >= PROMOTE_LEVEL
    }

    /// 同键下该词的真实使用次数;没有记录为 0。
    ///
    /// 这是个人证据里的 `whole_uses`:它只说明用户选过这个词,不是显式整句确认。
    /// 旧档案没有确认事件,`whole_confirmations` 永远保持 0。
    pub(crate) fn entry_uses(&self, key: &str, word: &str) -> u32 {
        self.entry(key, word).map_or(0, |entry| entry.memory.uses)
    }

    /// 纠正证据的半衰期(天)。只读记忆索引按同一口径把层级换算成收益。
    pub(crate) fn correction_half_life(&self) -> f64 {
        self.correction_half_life
    }

    /// 同键下刚被误选过、记忆仍够清楚:这个词不许占首位。
    pub fn penalized(&self, key: &str, word: &str) -> bool {
        let now = now();
        self.entry(key, word).is_some_and(|e| {
            e.miss
                .is_some_and(|at| retention(INITIAL_STABILITY, elapsed_days(at, now)) >= MISS_FLOOR)
        })
    }

    /// 记一次「在 key 下选了 word」。词典里有没有这个词一视同仁:每次使用都是证据。
    pub fn learn(&mut self, key: &str, word: &str) {
        self.learn_word(key, word, WordOrigin::Standalone);
    }

    /// 分段选词:作用域已经在提交时提取好。延迟事务只保存两字左邻作用域,
    /// 不保存完整宿主左文。
    pub(crate) fn learn_fragment_scoped(
        &mut self,
        key: &str,
        word: &str,
        scope: Option<[char; 2]>,
    ) {
        self.learn_word(key, word, WordOrigin::Fragment(scope));
    }

    fn learn_word(&mut self, key: &str, word: &str, origin: WordOrigin) {
        if key.is_empty() || word.is_empty() {
            return;
        }
        let now = now();
        let new_key = !self.words.contains_key(key);
        let entries = self.words.entry(key.to_string()).or_default();
        match entries.iter_mut().find(|e| e.word == word) {
            Some(entry) => {
                entry.memory.reinforce(now);
                // 重新选中它,之前的误选记号就不再适用。
                entry.miss = None;
                match origin {
                    WordOrigin::Standalone => entry.fragment_contexts = None,
                    WordOrigin::Fragment(Some(context)) => {
                        if let Some(scope) = &mut entry.fragment_contexts {
                            scope.insert(context);
                        }
                    }
                    WordOrigin::Fragment(None) => {}
                }
            }
            None => {
                let mut memory = Memory::default();
                memory.reinforce(now);
                entries.push(WordEntry {
                    word: word.to_string(),
                    memory,
                    miss: None,
                    corrected: Corrected::default(),
                    fragment_contexts: match origin {
                        WordOrigin::Standalone => None,
                        WordOrigin::Fragment(context) => Some(context.into_iter().collect()),
                    },
                });
                self.count += 1;
            }
        }
        if new_key {
            self.index_key(key);
        }
        // 同一个词可能用简拼和全拼各学过一次;联想取更完整的那条键。
        if self
            .word_keys
            .get(word)
            .is_none_or(|old| old.len() < key.len())
        {
            self.word_keys.insert(word.to_string(), key.to_string());
        }
        self.touch();
    }

    /// 一次纠正证据:用户在本键的非首选位置主动选了 `word`。
    /// 只加在已有词条上;`learn` 总在它之前调用,所以词条一定存在。
    pub fn correction(&mut self, key: &str, word: &str) {
        let now = now();
        if let Some(entry) = self.entry_mut(key, word) {
            entry.corrected.count = entry.corrected.count.saturating_add(1);
            entry.corrected.last = now;
            self.touch();
        }
    }

    /// 误选:上屏后立刻删掉重打并改选了别的词。撤销这次选择的强化,并记下误选时刻。
    pub fn mispick(&mut self, key: &str, word: &str) {
        let now = now();
        if let Some(entry) = self.entry_mut(key, word) {
            entry.memory.weaken();
            // 直接改掉的一次纠正不再算数:不能靠一次误选永久占首位。
            entry.corrected.count = entry.corrected.count.saturating_sub(1);
            entry.miss = Some(now);
            for picks in self.recent.values_mut() {
                picks.retain(|_, pick| pick.key != key || pick.word != word);
            }
            self.touch();
        }
    }

    /// 误选的词也要从原样输入缓存里减弱:上屏后立刻改选,说明那次整串选择不作数。
    pub fn mispick_raw(&mut self, typed: &str, word: &str) {
        if let Some(entries) = self.raw.get_mut(typed)
            && let Some(entry) = entries.iter_mut().find(|entry| entry.word == word)
        {
            entry.memory.weaken();
            self.touch();
        }
    }

    pub(crate) fn remember_pick(&mut self, scheme: &'static str, typed: &str, pick: RecentPick) {
        self.recent.retain(|_, picks| {
            picks.retain(|_, entry| pick.at.saturating_sub(entry.at) <= RECENT_PICK_SECS);
            !picks.is_empty()
        });
        self.recent
            .entry(scheme)
            .or_default()
            .insert(typed.to_owned(), pick);
    }

    pub(crate) fn recent_pick(&self, scheme: &str, typed: &str) -> Option<&RecentPick> {
        let pick = self.recent.get(scheme)?.get(typed)?;
        (now().saturating_sub(pick.at) <= RECENT_PICK_SECS
            && self.entry(&pick.key, &pick.word).is_some_and(|entry| {
                entry.memory.uses > 0 && entry.miss.is_none_or(|miss| miss < pick.at)
            }))
        .then_some(pick)
    }

    pub(crate) fn forget_pick(&mut self, scheme: &str, typed: &str, word: &str) -> bool {
        let Some(picks) = self.recent.get_mut(scheme) else {
            return false;
        };
        if picks.get(typed).is_some_and(|pick| pick.word == word) {
            picks.remove(typed);
            return true;
        }
        false
    }

    pub(crate) fn learn_english(&mut self, word: &str) {
        if !is_english_word(word) {
            return;
        }
        let key = word.to_ascii_lowercase();
        let entry = self
            .english
            .entry(key.clone())
            .or_insert_with(|| EnglishEntry {
                word: word.to_owned(),
                key,
                uses: 0,
                confirmations: 0,
                last: 0,
            });
        entry.word.clear();
        entry.word.push_str(word);
        entry.uses = entry.uses.saturating_add(1);
        entry.confirmations = entry.confirmations.saturating_add(1);
        entry.last = now();
        self.touch();
    }

    pub(crate) fn demote_english(&mut self, word: &str) -> bool {
        let key = word.to_ascii_lowercase();
        if let Some(entry) = self.english.get_mut(&key) {
            entry.uses = entry.uses.saturating_sub(1);
            entry.confirmations = entry.confirmations.saturating_sub(1);
            if entry.uses == 0 && entry.confirmations == 0 {
                self.english.remove(&key);
            }
            self.touch();
            true
        } else {
            false
        }
    }

    /// 按小写键查询用户英文词,接受任意 ASCII 大小写。
    pub fn english_entry(&self, key: &str) -> Option<&EnglishEntry> {
        self.english.get(&key.to_ascii_lowercase())
    }

    /// 取匹配前缀的英文词,按小写键排序。
    pub fn english_matches_prefix(&self, prefix: &str) -> Vec<&EnglishEntry> {
        if prefix.is_empty() || !prefix.is_ascii() {
            return Vec::new();
        }
        let prefix = prefix.to_ascii_lowercase();
        self.english
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(_, entry)| entry)
            .collect()
    }

    /// 跳过:同键下用户选了排在它后面的候选,它减弱一次。
    /// 纠正证据同样撤回一次,反复越过会把它从首位压下去。
    pub fn skip(&mut self, key: &str, word: &str) {
        if let Some(entry) = self.entry_mut(key, word) {
            entry.memory.weaken();
            entry.corrected.count = entry.corrected.count.saturating_sub(1);
            self.touch();
        }
    }

    /// 原样输入记忆:用户敲的击键串 `typed`(小写、无隔音符)上屏了 `word`。同一击键串下改选了别的词,
    /// 之前学过的词被越过一次,减弱一次。`context` 是上屏时的左邻,击键缓存只在这些
    /// 左邻下回放(旧档案不限作用域)。
    pub fn learn_raw(&mut self, typed: &str, word: &str, context: &str) {
        self.learn_raw_scoped(typed, word, fragment_context(context));
    }

    /// 与 [`Self::learn_raw`] 同效,作用域由提交事务提前提取。
    pub(crate) fn learn_raw_scoped(&mut self, typed: &str, word: &str, scope: Option<[char; 2]>) {
        if typed.is_empty() || word.is_empty() {
            return;
        }
        let now = now();
        let entries = self.raw.entry(typed.to_string()).or_default();
        for entry in entries.iter_mut().filter(|entry| entry.word != word) {
            entry.memory.weaken();
        }
        match entries.iter_mut().find(|entry| entry.word == word) {
            Some(entry) => {
                entry.memory.reinforce(now);
                if let Some(contexts) = &mut entry.contexts {
                    contexts.insert(scope);
                }
            }
            None => {
                let mut memory = Memory::default();
                memory.reinforce(now);
                entries.push(RawEntry {
                    word: word.to_string(),
                    memory,
                    contexts: Some([scope].into_iter().collect()),
                });
            }
        }
        self.touch();
    }

    /// 击键串 `typed` 上屏过的词:(词, 缓存层级, 使用次数)。只在见过的左邻下命中。
    pub(crate) fn raw_words(&self, typed: &str, context: &str) -> Vec<(&str, f64, u32)> {
        let now = now();
        let scope = fragment_context(context);
        self.raw.get(typed).map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .filter(|entry| {
                    entry
                        .contexts
                        .as_ref()
                        .is_none_or(|set| set.contains(&scope))
                })
                .map(|entry| {
                    (
                        entry.word.as_str(),
                        entry.memory.cache_level(now),
                        entry.memory.uses,
                    )
                })
                .collect()
        })
    }

    /// 记录一段已上屏词序的相邻转移;`previous` 是上一段上屏的最后一个词。
    pub fn learn_transitions(&mut self, previous: Option<&str>, words: &[String]) {
        let now = now();
        let mut prev = previous.map(str::to_owned);
        let mut changed = false;
        for word in words {
            if word.is_empty() {
                prev = None;
                continue;
            }
            if let Some(left) = prev.as_deref() {
                self.transitions
                    .entry(left.to_string())
                    .or_default()
                    .entry(word.clone())
                    .or_default()
                    .reinforce(now);
                changed = true;
            }
            prev = Some(word.clone());
        }
        if changed {
            self.touch();
        }
    }

    /// 一个候选词序列在当前前词下的词序加分。
    pub fn transition_bonus(&self, previous: Option<&str>, words: &[String]) -> f64 {
        if self.transitions.is_empty() {
            return 0.0;
        }
        let now = now();
        let mut prev = previous;
        let mut bonus = 0.0;
        for word in words {
            if word.is_empty() {
                prev = None;
                continue;
            }
            // 只看多字词:单字的前后搭配是字级噪声,不能靠词序把切分拉偏。
            if let Some(left) = prev
                && multi_char(left)
                && multi_char(word)
                && let Some(memory) = self
                    .transitions
                    .get(left)
                    .and_then(|next| next.get(word.as_str()))
            {
                let level = memory.level(now);
                if level > 0.0 {
                    bonus += transition_step_gain(level);
                }
            }
            prev = Some(word.as_str());
        }
        bonus.min(TRANSITION_BONUS_MAX)
    }

    /// 上一词之后用户接过的词,按有效层级从高到低。下一词联想只用本机形成的词序。
    pub fn predict_next(&self, previous: Option<&str>, limit: usize) -> Vec<String> {
        let (Some(previous), now) = (previous, now()) else {
            return Vec::new();
        };
        let Some(next) = self.transitions.get(previous) else {
            return Vec::new();
        };
        let mut out: Vec<(f64, &str)> = next
            .iter()
            .map(|(word, memory)| (memory.level(now), word.as_str()))
            .filter(|(level, _)| *level > 0.0)
            .collect();
        let by_rank =
            |a: &(f64, &str), b: &(f64, &str)| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1));
        let keep = limit.min(out.len());
        if keep < out.len() {
            out.select_nth_unstable_by(keep, by_rank);
            out.truncate(keep);
        }
        out.sort_by(by_rank);
        out.into_iter().map(|(_, word)| word.to_string()).collect()
    }

    /// 词对应的最完整拼音键;联想据此判断用户当前输入是否在打这个词。
    pub fn key_for_word(&self, word: &str) -> Option<&str> {
        self.word_keys.get(word).map(String::as_str)
    }

    /// 置顶一个词在 `key` 下;同一键重复置顶覆盖旧值。
    pub fn pin(&mut self, key: &str, word: &str) {
        if key.is_empty() || word.is_empty() || self.pinned.get(key).is_some_and(|old| old == word)
        {
            return;
        }
        self.pinned.insert(key.to_string(), word.to_string());
        self.touch();
    }

    /// `key` 下的置顶词。
    pub fn pinned(&self, key: &str) -> Option<&str> {
        self.pinned.get(key).map(String::as_str)
    }

    /// 新键入表时建首字母变体与前缀。键只增不删,所以不维护删除。
    pub(crate) fn index_key(&mut self, key: &str) {
        for variant in variants(key) {
            for (at, _) in variant.match_indices('\'') {
                self.prefixes.insert(variant[..=at].to_string());
            }
            self.by_initials
                .entry(variant)
                .or_default()
                .push(key.to_string());
        }
    }

    /// 这组首字母串(见 `Lexicon` 的 `initials_of`)命中的学习键,排序去重,不扫描用户词库。
    pub(crate) fn matching_keys(&self, lookups: &[String]) -> Vec<&str> {
        let mut keys: Vec<&str> = lookups
            .iter()
            .filter_map(|lookup| self.by_initials.get(lookup))
            .flatten()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// 学习键对应的词条(可写,导入纠正证据用)。
    pub(crate) fn entries_mut(&mut self, key: &str) -> &mut [WordEntry] {
        self.words.get_mut(key).map_or(&mut [], Vec::as_mut_slice)
    }

    /// 学习键对应的词条。
    pub(crate) fn entries(&self, key: &str) -> &[WordEntry] {
        self.words.get(key).map_or(&[], Vec::as_slice)
    }

    /// 这组首字母串能否继续接成更长的用户键(前缀命中即可,允许误报,不漏词)。
    pub(crate) fn may_extend(&self, lookups: &[String]) -> bool {
        lookups
            .iter()
            .any(|lookup| self.prefixes.contains(&format!("{lookup}'")))
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.raw.is_empty() && self.english.is_empty()
    }

    /// 纠正证据的半衰期(天)。设置页/实验可调;0 表示纠正证据立即失效。
    pub fn set_correction_half_life(&mut self, days: f64) {
        let days = if days.is_finite() {
            days.max(0.0)
        } else {
            42.0
        };
        if self.correction_half_life != days {
            self.correction_half_life = days;
            self.touch();
        }
    }

    /// 清空全部学习结果(词、原样输入缓存、词序、置顶与打字习惯)。
    /// 设置页的「重置个性化」与实验共用。
    pub fn reset(&mut self) {
        self.words.clear();
        self.by_initials.clear();
        self.prefixes.clear();
        self.count = 0;
        self.raw.clear();
        self.recent.clear();
        self.english.clear();
        self.transitions.clear();
        self.word_keys.clear();
        self.pinned.clear();
        self.typing = Typing::default();
        self.touch();
    }

    /// 词条总数。
    pub fn len(&self) -> usize {
        self.count + self.english.len()
    }

    /// 模糊组的打字习惯学习:选中一个模糊读法时调用;`context` 是上屏时的
    /// 左邻,习惯只在这些左邻下回放(旧档案不限作用域,与 `learn_raw` 同规)。
    pub fn learn_groups(&mut self, mask: u8, context: &str) {
        self.learn_groups_scoped(mask, group_scope(context));
    }

    /// 与 [`Self::learn_groups`] 同效,作用域由提交事务提前提取。
    pub(crate) fn learn_groups_scoped(&mut self, mask: u8, scope: Option<Option<[char; 2]>>) {
        self.typing.learn_groups(mask, scope, now());
        self.touch();
    }

    /// 命中这些模糊组时给候选的加分;只在见过的左邻下降低模糊代价,
    /// 精确首位保护不变。`scope` 是左邻三态:无从判断时习惯不生效。
    pub fn group_bonus(&self, mask: u8, scope: Option<Option<[char; 2]>>) -> f64 {
        self.typing.group_bonus(mask, scope, now())
    }

    /// 设置页展示用:各模糊组当前有效次数。
    pub fn group_stats(&self) -> Vec<(&'static str, u32)> {
        self.typing.group_stats(now())
    }

    /// 用户在快捷触发键下选了字面原文而不是动作候选。
    pub fn learn_literal(&mut self, key: &str, action: &str) {
        self.typing.learn_literal(key, action, now());
        self.touch();
    }

    /// 按贡献账本反向撤销一次提交的全部学习结果。
    ///
    /// 与 [`apply_learning_delta`](crate::apply_learning_delta) 逐条对应:
    /// 词记忆/原串记忆减回一次使用,纠正证据减一,跳过与误选恢复当时减掉的
    /// 使用并抵消纠正,模糊组/快捷字面/词序/近期选择/英文词各自撤回。
    /// 只用于精确撤回,不是新的打分路径;返回实际变化过的条目数。
    pub(crate) fn withdraw_contributions(&mut self, contributions: &[Contribution]) -> usize {
        let now = now();
        let mut changed = 0usize;
        for contribution in contributions {
            let touched = match contribution {
                Contribution::Word { key, word, .. } => {
                    if let Some(entry) = self.entry_mut(key, word) {
                        entry.memory.weaken();
                        true
                    } else {
                        false
                    }
                }
                Contribution::Raw { typed, word, .. } => self
                    .raw
                    .get_mut(typed)
                    .and_then(|entries| entries.iter_mut().find(|entry| entry.word == *word))
                    .is_some_and(|entry| {
                        entry.memory.weaken();
                        true
                    }),
                Contribution::Correction { key, word } => {
                    if let Some(entry) = self.entry_mut(key, word) {
                        entry.corrected.count = entry.corrected.count.saturating_sub(1);
                        true
                    } else {
                        false
                    }
                }
                Contribution::Skip {
                    key,
                    word,
                    restore_uses,
                    restore_correction,
                } => {
                    if let Some(entry) = self.entry_mut(key, word) {
                        if *restore_uses {
                            entry.memory.restore();
                        }
                        if *restore_correction {
                            entry.corrected.count = entry.corrected.count.saturating_add(1);
                        }
                        true
                    } else {
                        false
                    }
                }
                Contribution::Mispick {
                    key,
                    word,
                    restore_uses,
                    restore_correction,
                    prior_miss,
                } => {
                    if let Some(entry) = self.entry_mut(key, word) {
                        if *restore_uses {
                            entry.memory.restore();
                        }
                        if *restore_correction {
                            entry.corrected.count = entry.corrected.count.saturating_add(1);
                        }
                        entry.miss = *prior_miss;
                        true
                    } else {
                        false
                    }
                }
                Contribution::Groups { mask } => self.typing.withdraw_groups(*mask, now),
                Contribution::Transition { previous, words } => {
                    self.withdraw_transitions(previous.as_deref(), words)
                }
                Contribution::RecentPick {
                    scheme,
                    typed,
                    word,
                    ..
                } => self.forget_pick(scheme, typed, word),
                Contribution::English { word } => self.demote_english(word),
                Contribution::Literal { key, action } => {
                    self.typing.withdraw_literal(key, action, now)
                }
                Contribution::Neural { .. } => false,
            };
            if touched {
                changed += 1;
            }
        }
        if changed > 0 {
            self.touch();
        }
        changed
    }

    /// 与 [`Self::learn_transitions`] 对称:把一次提交记下的相邻词序各减回一次。
    fn withdraw_transitions(&mut self, previous: Option<&str>, words: &[String]) -> bool {
        let mut changed = false;
        let mut prev = previous.map(str::to_owned);
        for word in words {
            if word.is_empty() {
                prev = None;
                continue;
            }
            if let Some(left) = prev.as_deref()
                && let Some(memory) = self
                    .transitions
                    .get_mut(left)
                    .and_then(|next| next.get_mut(word.as_str()))
            {
                memory.weaken();
                changed = true;
            }
            prev = Some(word.clone());
        }
        changed
    }

    /// 快捷词被选择字面原文的有效次数;够多了就不再注入动作候选。
    pub fn literal_picks(&self, key: &str, action: &str) -> u32 {
        self.typing.literal_picks(key, action, now())
    }
}
