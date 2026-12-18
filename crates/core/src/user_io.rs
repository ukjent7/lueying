//! 用户词库的导出与导入。与学习逻辑分开。
//!
//! # 来源分层(显式手工词库 vs 自动证据)
//!
//! 自动学习(`DefaultTop1` / 自动落定 / 分段造词)只作为**可撤销的内存投影**
//! 存在,不得经明文 `user.tsv` 外流。这里的做法是把每条学习事实的来源记进
//! **本实例持有**的内容寻址账本([`OriginIndex`]),导出时逐条硬过滤:
//!
//! * [`EntrySource::Manual`]:用户显式维护的词条,只有这一类能导出;
//! * [`EntrySource::Auto`]:引擎自动确认的弱证据,永远不导出;
//! * [`EntrySource::Legacy`]:来源不明的旧档案,只读隔离,等用户显式迁移。
//!
//! 账本不再是进程级静态表:两个 `UserDict` 实例各自登记自己的来源,同一
//! 事实在不同实例里的频次互不影响。没有登记来源的事实默认**不可导出**;
//! 直接的手工写入(显式导入、显式管理维护)会登记 [`EntrySource::Manual`]。
//!
//! 账本记的是**执行后的状态**(次数/时刻/纠正数)。之后任何显式写入推进了
//! 同一条记录,账本自动失效,导出恢复;因此自动证据不能永久压住手工词条。
//! 账本有硬上界;满了以后新的自动证据**拒绝入账**(对应的学习动作不落到
//! 共享词库),宁可少学也不泄漏。
//!
//! 文件是制表符分隔的行,首字段是记录类型,每行一条记录,按内容排序,导出稳定:
//!
//! - `w 键 词 次数 稳定度 最近时刻 误选时刻`:读音词记忆,误选时刻为 0 表示没有。
//! - `x 键 词 纠正次数 最近时刻`:非首选位置被主动选中的证据;紧跟在对应的 `w` 行后面。
//! - `f 键 词 次数 最近时刻 左邻串`:相同 `w` 版本的片段作用域,每两字一个左邻,可为空。
//! - `r 击键串 词 次数 稳定度 最近时刻`:原样输入记忆。
//! - `t 前词 后词 次数 稳定度 最近时刻`:词序记忆。
//! - `g 模糊组 次数 时刻 左邻串`:打字习惯,模糊组;左邻串与 `r` 同构,旧档案可无此列。
//! - `a 键 快捷动作 次数 时刻`:打字习惯,快捷词的字面选择。
//! - `p 键 词`:置顶。
//! - `e 小写键 词 次数 主动确认次数 最近时刻`:用户英文词记忆。
//!
//! 数字用 Rust 默认的最短往返格式输出,导入后逐位相等。坏行整行跳过;
//! 同一条记录重复导入时取较新的那份,不累加。

use super::*;
use crate::commit_intent::{EntrySource, LearningAction};
use crate::user_typing::Weekly;
use lueying_dict::syllables::FUZZY_GROUPS;

/// 导出闸门。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportGate {
    /// 默认:只导出显式手工词条。
    ExplicitOnly,
    /// 诊断/回放:导出进程内全部内容(自动证据也在内)。
    ///
    /// 它**不是**文件边界,任何写盘/应答都必须用 [`ExportGate::ExplicitOnly`]。
    Everything,
}

/// 一条学习事实的身份。只含键与词面,不含正文。
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum OriginFact {
    Word { key: String, word: String },
    Raw { typed: String, word: String },
    English { key: String },
    Transition { previous: String, next: String },
    Group { index: usize },
    Literal { key: String, action: String },
    Pinned { key: String },
}

/// 账本里一条事实的来源与登记时的状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OriginMark {
    source: EntrySource,
    uses: u32,
    last: u64,
    /// 纠正次数/确认次数一类附属计数。
    aux: u32,
}

/// 来源账本上界。满了以后新的自动证据只拒收,绝不回退成「不记来源」。
const MAX_ORIGIN_MARKS: usize = 4096;

/// 内容寻址的来源账本。每个词库实例一份。
#[derive(Debug)]
pub(super) struct OriginIndex {
    marks: BTreeMap<OriginFact, OriginMark>,
    /// 因满额而被拒收的自动证据数;非零说明「宁可少学也没有泄漏」。
    overflow: u64,
    /// 本实例出现过自动/旧档案来源后,未登记来源的事实默认不可导出。
    ///
    /// 全新实例的直接写入就是显式管理维护,因此默认放行;第一次出现自动/
    /// 旧档案来源时,先把当时已有的未登记事实固化成手工来源,再转入
    /// 「来源不明 = 不导出」。此后新增的未登记事实才是真正的未知来源。
    unknown_hidden: bool,
    /// 用户是否已显式迁移本实例里的全部旧档案。
    ///
    /// 只有迁移完成、且隔离层已空时,文件边界才允许用显式快照替换
    /// 原来的无头旧文件;否则原件一个字节都不动。
    legacy_migrated: bool,
}

impl Default for OriginIndex {
    /// 新建词库的入口就是显式管理维护,先允许直接写入导出。
    fn default() -> Self {
        Self::manual_open()
    }
}

impl OriginIndex {
    /// 严格账本:没有登记来源的事实默认不可导出。
    #[cfg(test)]
    const fn new() -> Self {
        Self {
            marks: BTreeMap::new(),
            overflow: 0,
            unknown_hidden: true,
            legacy_migrated: false,
        }
    }

    /// 新建 `UserDict` 的显式管理维护窗口:直接写入按手工证据处理。
    const fn manual_open() -> Self {
        Self {
            marks: BTreeMap::new(),
            overflow: 0,
            unknown_hidden: false,
            legacy_migrated: false,
        }
    }

    /// 本实例有未知来源事实时是否拒绝导出。
    const fn denies_unknown(&self) -> bool {
        self.unknown_hidden
    }

    /// 登记一条事实的来源与当前状态。满额时拒收新事实(返回 `false`)。
    fn mark(&mut self, fact: OriginFact, mark: OriginMark) -> bool {
        if let Some(slot) = self.marks.get_mut(&fact) {
            *slot = mark;
            return true;
        }
        if self.marks.len() >= MAX_ORIGIN_MARKS {
            // 手工证据永远优先:满了先淘汰一条非手工标记,绝不把用户的
            // 显式维护写回成「来源不明」。自动证据仍然拒收。
            if mark.source == EntrySource::Manual
                && let Some(victim) = self
                    .marks
                    .iter()
                    .find(|(_, slot)| slot.source != EntrySource::Manual)
                    .map(|(fact, _)| fact.clone())
            {
                self.marks.remove(&victim);
            } else {
                self.overflow = self.overflow.saturating_add(1);
                return false;
            }
        }
        self.marks.insert(fact, mark);
        true
    }

    /// 显式导入/显式写入让同一条事实重新成为手工证据。
    fn clear(&mut self, fact: &OriginFact) {
        self.marks.remove(fact);
    }

    /// 来源不明的未登记事实按「不可导出」处理。
    fn deny_unknown(&mut self) {
        self.unknown_hidden = true;
    }

    /// 用户已显式迁移旧档案,且隔离层已空。文件边界可据此迁移原文件。
    const fn legacy_migration_allowed(&self) -> bool {
        self.legacy_migrated
    }

    /// 手工来源重新占主导后,允许本实例的直接写入按手工证据导出。
    fn refresh_unknown_policy(&mut self) {
        self.unknown_hidden = self
            .marks
            .values()
            .any(|mark| mark.source != EntrySource::Manual);
    }

    /// 该条记录当前是否必须从明文导出里过滤掉。
    ///
    /// 只有登记时的状态**逐字段仍然相同**才过滤:任何后续写入(显式或自动)
    /// 都会改变计数/时刻,账本随即失效。显式写入走
    /// [`UserDict::clear_action_origin`] 主动清标记,因此「自动证据压住手工
    /// 词条」在正常时序下不可能发生。
    fn hidden(&self, fact: &OriginFact, uses: u32, last: u64, aux: u32) -> bool {
        let Some(mark) = self.marks.get(fact) else {
            // 未知来源默认不可导出;全新实例的直接写入是显式管理维护,
            // 由 `unknown_hidden` 的实例状态决定是否放行。
            return self.denies_unknown();
        };
        !mark.source.is_exportable() && uses == mark.uses && last == mark.last && aux == mark.aux
    }

    /// 把仍处于隔离状态的旧档案事实迁成手工来源;返回迁走的条数。
    fn adopt_legacy(&mut self) -> usize {
        let before = self.marks.len();
        self.marks
            .retain(|_, mark| mark.source != EntrySource::Legacy);
        before - self.marks.len()
    }

    fn legacy_count(&self) -> usize {
        self.marks
            .values()
            .filter(|mark| mark.source == EntrySource::Legacy)
            .count()
    }
}

/// 旧档案隔离导入的聚合结果;只含数字,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LegacyImportReport {
    /// 成功导入并标成只读隔离的记录数。
    pub records: usize,
    /// 因来源账本满额而被拒收的记录数;非零表示整份档案要用户再确认。
    pub rejected: usize,
}

impl LegacyImportReport {
    /// 是否有任何记录进了只读隔离层。
    pub const fn quarantined(self) -> bool {
        self.records > 0
    }
}

/// 一次导入的行级结果。只含数字,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImportReport {
    /// 非空行数。
    pub lines: usize,
    /// 成功解析/合并的行数。
    pub imported: usize,
    /// 无法解析或无法合并的行数;非零表示文件可能已损坏。
    pub skipped: usize,
}

impl ImportReport {
    /// 整份快照是否逐行可解析、可合并。
    pub const fn is_clean(self) -> bool {
        self.skipped == 0
    }
}

/// 来源账本的只读快照;只含聚合数字。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OriginSummary {
    pub marks: usize,
    pub auto: usize,
    pub legacy: usize,
    pub overflow: u64,
}

impl UserDict {
    /// 导出为行文本:只含显式手工词条。
    ///
    /// 自动证据与来源不明的旧档案在这里被硬过滤。这是唯一的文件/应答边界。
    pub fn export(&self) -> String {
        self.export_gated(ExportGate::ExplicitOnly)
    }

    /// 导出进程内全部内容,含自动证据。
    ///
    /// 只用于回放、对比与诊断。**任何写盘或对外应答都不得用它。**
    pub fn export_everything(&self) -> String {
        self.export_gated(ExportGate::Everything)
    }

    /// 来源账本的聚合视图。
    pub fn origin_summary(&self) -> OriginSummary {
        let index = &self.origin;
        let mut summary = OriginSummary {
            marks: index.marks.len(),
            auto: 0,
            legacy: 0,
            overflow: index.overflow,
        };
        for mark in index.marks.values() {
            match mark.source {
                EntrySource::Auto => summary.auto += 1,
                EntrySource::Legacy => summary.legacy += 1,
                EntrySource::Manual => {}
            }
        }
        summary
    }

    fn export_gated(&self, gate: ExportGate) -> String {
        let index = &self.origin;
        let visible = |fact: &OriginFact, uses: u32, last: u64, aux: u32| {
            gate == ExportGate::Everything || !index.hidden(fact, uses, last, aux)
        };
        let mut out = String::new();
        for (key, entries) in in_key_order(&self.words) {
            let mut entries: Vec<&WordEntry> = entries.iter().collect();
            entries.sort_by(|a, b| a.word.cmp(&b.word));
            for e in entries {
                let m = e.memory;
                let fact = OriginFact::Word {
                    key: key.clone(),
                    word: e.word.clone(),
                };
                if !visible(&fact, m.uses, m.last, e.corrected.count) {
                    continue;
                }
                out.push_str(&format!(
                    "w\t{key}\t{}\t{}\t{}\t{}\t{}\n",
                    e.word,
                    m.uses,
                    m.stability,
                    m.last,
                    e.miss.unwrap_or(0)
                ));
                if e.corrected.count > 0 {
                    out.push_str(&format!(
                        "x\t{key}\t{}\t{}\t{}\n",
                        e.word, e.corrected.count, e.corrected.last
                    ));
                }
                if let Some(scope) = &e.fragment_contexts {
                    let contexts: String = scope.iter().flatten().collect();
                    out.push_str(&format!(
                        "f\t{key}\t{}\t{}\t{}\t{contexts}\n",
                        e.word, m.uses, m.last
                    ));
                }
            }
        }
        for (typed, entries) in in_key_order(&self.raw) {
            let mut entries: Vec<&RawEntry> = entries.iter().collect();
            entries.sort_by(|a, b| a.word.cmp(&b.word));
            for e in entries {
                let m = e.memory;
                let fact = OriginFact::Raw {
                    typed: typed.clone(),
                    word: e.word.clone(),
                };
                if !visible(&fact, m.uses, m.last, 0) {
                    continue;
                }
                out.push_str(&format!(
                    "r\t{typed}\t{}\t{}\t{}\t{}",
                    e.word, m.uses, m.stability, m.last
                ));
                if let Some(contexts) = &e.contexts {
                    // 每个左邻一项:`*` 表示句首(无左邻),否则两个汉字。
                    let mut encoded = String::new();
                    for scope in contexts {
                        match scope {
                            Some([a, b]) => {
                                encoded.push(*a);
                                encoded.push(*b);
                            }
                            None => encoded.push('*'),
                        }
                    }
                    out.push_str(&format!("\t{encoded}"));
                }
                out.push('\n');
            }
        }
        for (prev, next) in in_key_order(&self.transitions) {
            for (word, m) in in_key_order(next) {
                let fact = OriginFact::Transition {
                    previous: prev.clone(),
                    next: word.clone(),
                };
                if !visible(&fact, m.uses, m.last, 0) {
                    continue;
                }
                out.push_str(&format!(
                    "t\t{prev}\t{word}\t{}\t{}\t{}\n",
                    m.uses, m.stability, m.last
                ));
            }
        }
        for (index, habit) in self.typing.groups.iter().enumerate() {
            if habit.stat.count > 0
                && visible(
                    &OriginFact::Group { index },
                    habit.stat.count,
                    habit.stat.ts,
                    0,
                )
            {
                out.push_str(&format!(
                    "g\t{}\t{}\t{}",
                    FUZZY_GROUPS[index], habit.stat.count, habit.stat.ts
                ));
                if let Some(contexts) = &habit.contexts {
                    // 与 `r` 记录同构:每个左邻一项,`*` 表示句首(无左邻)。
                    let mut encoded = String::new();
                    for scope in contexts {
                        match scope {
                            Some([a, b]) => {
                                encoded.push(*a);
                                encoded.push(*b);
                            }
                            None => encoded.push('*'),
                        }
                    }
                    out.push_str(&format!("\t{encoded}"));
                }
                out.push('\n');
            }
        }
        for ((key, action), stat) in in_key_order(&self.typing.literal) {
            let fact = OriginFact::Literal {
                key: key.clone(),
                action: action.clone(),
            };
            if !visible(&fact, stat.count, stat.ts, 0) {
                continue;
            }
            out.push_str(&format!(
                "a\t{key}\t{action}\t{}\t{}\n",
                stat.count, stat.ts
            ));
        }
        for (key, word) in in_key_order(&self.pinned) {
            let fact = OriginFact::Pinned { key: key.clone() };
            if !visible(&fact, 1, 0, 0) {
                continue;
            }
            out.push_str(&format!("p\t{key}\t{word}\n"));
        }
        for entry in self.english.values() {
            let fact = OriginFact::English {
                key: entry.key.clone(),
            };
            if !visible(&fact, entry.uses, entry.last, entry.confirmations) {
                continue;
            }
            out.push_str(&format!(
                "e\t{}\t{}\t{}\t{}\t{}\n",
                entry.key, entry.word, entry.uses, entry.confirmations, entry.last
            ));
        }
        out
    }

    /// 从 [`Self::export`] 的输出导入。坏行跳过;已有记录按较新的那份合并。
    ///
    /// 显式导入属于手工证据:同一事实的来源被登记为
    /// [`EntrySource::Manual`],自动/旧档案标记随之失效。
    pub fn import(&mut self, text: &str) {
        let report = self.import_lines(text);
        if report.imported > 0 {
            self.touch();
        }
    }

    /// 严格导入一份显式快照:任何无法解析/无法合并的非空行都计入
    /// [`ImportReport::skipped`],由调用方决定是否整份拒收。
    ///
    /// 只用于文件边界;普通 [`Self::import`] 仍保持「坏行跳过」的宽容语义。
    pub fn import_explicit_snapshot(&mut self, text: &str) -> ImportReport {
        let report = self.import_lines(text);
        if report.imported > 0 {
            self.touch();
        }
        report
    }

    /// 逐行导入并给成功的事实登记手工来源。
    fn import_lines(&mut self, text: &str) -> ImportReport {
        let mut report = ImportReport::default();
        let mut manual = Vec::new();
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            report.lines += 1;
            let fields: Vec<&str> = line.split('\t').collect();
            let facts = origin_facts(&fields);
            if self.import_fields(&fields) {
                report.imported += 1;
                manual.extend(facts);
            } else {
                report.skipped += 1;
            }
        }
        for fact in manual {
            self.mark_fact_manual(&fact);
        }
        self.origin.refresh_unknown_policy();
        report
    }

    fn import_fields(&mut self, fields: &[&str]) -> bool {
        match *fields {
            ["w", key, word, uses, stability, last, miss] => {
                let (Some(memory), Some(miss)) =
                    (memory(uses, stability, last), miss.parse::<u64>().ok())
                else {
                    return false;
                };
                self.import_word(key, word, memory, (miss != 0).then_some(miss))
            }
            ["f", key, word, uses, last, contexts] => {
                let (Ok(uses), Ok(last)) = (uses.parse::<u32>(), last.parse::<u64>()) else {
                    return false;
                };
                let mut scope = BTreeSet::new();
                let mut chars = contexts.chars();
                while let Some(left) = chars.next() {
                    let Some(right) = chars.next() else {
                        return false;
                    };
                    if !is_context_han(left) || !is_context_han(right) {
                        return false;
                    }
                    scope.insert([left, right]);
                }
                let Some(entry) = self.entries_mut(key).iter_mut().find(|e| e.word == word) else {
                    return false;
                };
                if (entry.memory.last, entry.memory.uses) != (last, uses) {
                    return false;
                }
                entry
                    .fragment_contexts
                    .get_or_insert_with(BTreeSet::new)
                    .extend(scope);
                true
            }
            ["r", typed, word, uses, stability, last, ref rest @ ..] => {
                let Some(memory) = memory(uses, stability, last) else {
                    return false;
                };
                if typed.is_empty() || word.is_empty() {
                    return false;
                }
                let contexts = match rest {
                    [] => None,
                    [encoded] => match parse_scope(encoded) {
                        Some(scope) => Some(scope),
                        None => return false,
                    },
                    _ => return false,
                };
                let entries = self.raw.entry(typed.to_string()).or_default();
                match entries.iter_mut().find(|entry| entry.word == word) {
                    Some(entry) => {
                        absorb(&mut entry.memory, memory);
                        if let Some(scope) = contexts {
                            entry
                                .contexts
                                .get_or_insert_with(BTreeSet::new)
                                .extend(scope);
                        }
                    }
                    None => entries.push(RawEntry {
                        word: word.to_string(),
                        memory,
                        contexts,
                    }),
                }
                true
            }
            ["t", prev, word, uses, stability, last] => {
                let Some(memory) = memory(uses, stability, last) else {
                    return false;
                };
                if prev.is_empty() || word.is_empty() {
                    return false;
                }
                let slot = self
                    .transitions
                    .entry(prev.to_string())
                    .or_default()
                    .entry(word.to_string())
                    .or_default();
                absorb(slot, memory);
                true
            }
            ["g", name, count, ts, ref rest @ ..] => {
                let (Ok(count), Ok(ts)) = (count.parse::<u32>(), ts.parse::<u64>()) else {
                    return false;
                };
                let Some(index) = FUZZY_GROUPS.iter().position(|group| *group == name) else {
                    return false;
                };
                let contexts = match rest {
                    [] => None,
                    [encoded] => match parse_scope(encoded) {
                        Some(scope) => Some(scope),
                        None => return false,
                    },
                    _ => return false,
                };
                let habit = &mut self.typing.groups[index];
                if ts >= habit.stat.ts {
                    habit.stat = Weekly { count, ts };
                }
                if let Some(scope) = contexts {
                    habit
                        .contexts
                        .get_or_insert_with(BTreeSet::new)
                        .extend(scope);
                }
                true
            }
            ["a", key, action, count, ts] => {
                let Some((count, ts)) = parse_uint_pair(count, ts) else {
                    return false;
                };
                if key.is_empty() || action.is_empty() {
                    return false;
                }
                let stat = self
                    .typing
                    .literal
                    .entry((key.to_string(), action.to_string()))
                    .or_default();
                if ts >= stat.ts {
                    *stat = Weekly { count, ts };
                }
                true
            }
            ["x", key, word, count, last] => {
                let (Ok(count), Ok(last)) = (count.parse::<u32>(), last.parse::<u64>()) else {
                    return false;
                };
                if count == 0 || key.is_empty() || word.is_empty() {
                    return false;
                }
                // `x` 只给已存在的 `w` 行补纠正证据;导入顺序由导出保证。
                let Some(entry) = self.entries_mut(key).iter_mut().find(|e| e.word == word) else {
                    return false;
                };
                if last >= entry.corrected.last {
                    entry.corrected = Corrected { count, last };
                }
                true
            }
            ["p", key, word] => {
                if key.is_empty() || word.is_empty() {
                    return false;
                }
                self.pinned.insert(key.to_string(), word.to_string());
                true
            }
            ["e", key, word, uses, confirmations, last] => {
                let (Some((uses, last)), Ok(confirmations)) =
                    (parse_uint_pair(uses, last), confirmations.parse::<u32>())
                else {
                    return false;
                };
                if uses == 0
                    || confirmations > uses
                    || !is_english_word(word)
                    || word.to_ascii_lowercase() != key
                {
                    return false;
                }
                if self.english.get(key).is_some_and(|entry| {
                    (entry.last, entry.uses, entry.confirmations) >= (last, uses, confirmations)
                }) {
                    return false;
                }
                self.english.insert(
                    key.to_owned(),
                    EnglishEntry {
                        key: key.to_owned(),
                        word: word.to_owned(),
                        uses,
                        confirmations,
                        last,
                    },
                );
                true
            }
            _ => false,
        }
    }

    /// 执行一条学习动作。
    ///
    /// 与旧 `user_learn` 逐条等价;拆成单动作入口是为了让
    /// [`apply_learning_delta_with_source`](crate::commit_intent::apply_learning_delta_with_source)
    /// 在每条动作后立即登记来源。
    pub fn learn_action(&mut self, action: &LearningAction) {
        match action {
            LearningAction::Learn { key, word } => self.learn(key, word),
            LearningAction::LearnFragment { key, word, scope } => {
                self.learn_fragment_scoped(key, word, *scope);
            }
            LearningAction::LearnEnglish { word } => self.learn_english(word),
            LearningAction::LearnLiteral { key, action } => self.learn_literal(key, action),
            LearningAction::Skip { key, word } => self.skip(key, word),
            LearningAction::Mispick { key, word } => self.mispick(key, word),
            LearningAction::Correction { key, word } => self.correction(key, word),
            LearningAction::LearnGroups { mask, scope } => {
                self.learn_groups_scoped(*mask, *scope);
            }
            LearningAction::LearnTransitions { previous, words } => {
                self.learn_transitions(previous.as_deref(), words);
            }
            LearningAction::LearnRaw { typed, word, scope } => {
                self.learn_raw_scoped(typed, word, *scope);
            }
            LearningAction::RememberPick { scheme, pick } => {
                self.remember_pick(scheme, &pick.typed, pick.to_pick());
            }
        }
    }

    /// 来源账本是否还能容纳这条动作的全部事实。
    ///
    /// 自动证据必须在**写入之前**确认能登记来源:否则就宁可少学一条,也
    /// 不让没有来源标记的记录进共享词库(它会出现在明文导出里)。
    pub fn origin_admits(&self, action: &LearningAction) -> bool {
        let index = &self.origin;
        action_facts(action)
            .iter()
            .all(|fact| index.marks.contains_key(fact) || index.marks.len() < MAX_ORIGIN_MARKS)
    }

    /// 清掉一条学习动作对应事实的来源标记(显式写入让手工证据优先)。
    pub fn clear_action_origin(&mut self, action: &LearningAction) {
        let facts = action_facts(action);
        for fact in facts {
            self.origin.clear(&fact);
        }
    }

    /// 登记一条学习动作执行后的来源与状态。
    ///
    /// 状态取自**执行后**的记录:这样导出闸门能分辨「这条记录还是自动证据」
    /// 与「用户后来手工推进过它」。账本满额时自动证据拒收,绝不退化成不记来源。
    /// 手工来源同样登记,这样「来源不明默认不可导出」才有手工例外。
    pub fn mark_action_origin(&mut self, action: &LearningAction, source: EntrySource) {
        let facts = action_facts(action);
        if facts.is_empty() {
            return;
        }
        if source != EntrySource::Manual {
            self.begin_unknown_isolation();
        }
        for fact in facts {
            self.mark_fact_origin(fact, source);
        }
        self.origin.refresh_unknown_policy();
    }

    /// 进入「未知来源不可导出」状态。
    ///
    /// 第一次出现自动/旧档案来源时,当前词库里的未登记事实都来自显式管理
    /// 维护(直接 learn/import),先把它们固化成手工来源;之后新增的未登记
    /// 事实按未知来源拒绝导出。
    fn begin_unknown_isolation(&mut self) {
        if self.origin.denies_unknown() {
            return;
        }
        for fact in self.current_facts() {
            if !self.origin.marks.contains_key(&fact) {
                self.mark_fact_manual(&fact);
            }
        }
        self.origin.deny_unknown();
    }

    /// 当前词库里全部可导出事实的身份快照。只含键与词面,不含正文。
    fn current_facts(&self) -> Vec<OriginFact> {
        let mut facts = Vec::new();
        for (key, entries) in &self.words {
            for entry in entries {
                facts.push(OriginFact::Word {
                    key: key.clone(),
                    word: entry.word.clone(),
                });
            }
        }
        for (typed, entries) in &self.raw {
            for entry in entries {
                facts.push(OriginFact::Raw {
                    typed: typed.clone(),
                    word: entry.word.clone(),
                });
            }
        }
        for (previous, next) in &self.transitions {
            for word in next.keys() {
                facts.push(OriginFact::Transition {
                    previous: previous.clone(),
                    next: word.clone(),
                });
            }
        }
        for key in self.english.keys() {
            facts.push(OriginFact::English { key: key.clone() });
        }
        for index in 0..self.typing.groups.len() {
            facts.push(OriginFact::Group { index });
        }
        for (key, action) in self.typing.literal.keys() {
            facts.push(OriginFact::Literal {
                key: key.clone(),
                action: action.clone(),
            });
        }
        for key in self.pinned.keys() {
            facts.push(OriginFact::Pinned { key: key.clone() });
        }
        facts
    }

    /// 把一条当前事实登记成显式手工来源。
    fn mark_fact_manual(&mut self, fact: &OriginFact) {
        self.mark_fact_origin(fact.clone(), EntrySource::Manual);
    }

    fn mark_fact_origin(&mut self, fact: OriginFact, source: EntrySource) {
        let Some((uses, last, aux)) = self.fact_state(&fact) else {
            return;
        };
        self.origin.mark(
            fact,
            OriginMark {
                source,
                uses,
                last,
                aux,
            },
        );
    }

    /// 来源不明的旧档案:只读隔离导入。
    ///
    /// 不静默混进自动层,也不自动重写原文件:记录进内存投影但标成
    /// [`EntrySource::Legacy`],导出闸门一律过滤,等用户显式迁移
    /// (见 [`Self::adopt_legacy_entries`])。账本满额时整份档案拒收,宁愿
    /// 不导入任何一条,也不生成没有来源标记的记录。
    pub fn import_legacy_quarantined(&mut self, text: &str) -> LegacyImportReport {
        let mut report = LegacyImportReport::default();
        // 本实例从此不再把「没有来源」当成手工证据;即使整份档案被拒收,
        // 未知来源也保持不可导出。已有的显式管理维护词条先固化成手工来源。
        self.begin_unknown_isolation();
        self.origin.legacy_migrated = false;
        let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        let planned: Vec<Vec<OriginFact>> = lines
            .iter()
            .map(|line| origin_facts(&line.split('\t').collect::<Vec<_>>()))
            .collect();
        let need = planned
            .iter()
            .flatten()
            .filter(|fact| !self.origin.marks.contains_key(*fact))
            .count();
        if self.origin.marks.len().saturating_add(need) > MAX_ORIGIN_MARKS {
            report.rejected = lines.len();
            return report;
        }
        for (line, facts) in lines.into_iter().zip(planned) {
            let fields: Vec<&str> = line.split('\t').collect();
            if !self.import_fields(&fields) {
                continue;
            }
            for fact in facts {
                let Some((uses, last, aux)) = self.fact_state(&fact) else {
                    continue;
                };
                if self.origin.mark(
                    fact,
                    OriginMark {
                        source: EntrySource::Legacy,
                        uses,
                        last,
                        aux,
                    },
                ) {
                    report.records += 1;
                } else {
                    report.rejected += 1;
                }
            }
        }
        if report.records > 0 {
            self.touch();
        }
        report
    }

    /// 用户显式迁移旧档案:把仍处于隔离层的事实改成手工来源。
    ///
    /// 只改来源标记,不改任何计数;返回迁走的条数。
    pub fn adopt_legacy_entries(&mut self) -> usize {
        let adopted = self.origin.adopt_legacy();
        if adopted > 0 {
            self.origin.refresh_unknown_policy();
            self.origin.legacy_migrated = self.origin.legacy_count() == 0;
        }
        adopted
    }

    /// 旧档案隔离层里还有多少条事实。
    pub fn legacy_quarantined(&self) -> usize {
        self.origin.legacy_count()
    }

    /// 用户是否已显式迁移旧档案,且隔离层已空。
    pub fn legacy_migration_allowed(&self) -> bool {
        self.origin.legacy_migration_allowed()
    }

    /// 一条事实当前的(次数, 时刻, 附属计数)。
    fn fact_state(&self, fact: &OriginFact) -> Option<(u32, u64, u32)> {
        match fact {
            OriginFact::Word { key, word } => self
                .entries(key)
                .iter()
                .find(|entry| entry.word == *word)
                .map(|entry| (entry.memory.uses, entry.memory.last, entry.corrected.count)),
            OriginFact::Raw { typed, word } => self
                .raw
                .get(typed)?
                .iter()
                .find(|entry| entry.word == *word)
                .map(|entry| (entry.memory.uses, entry.memory.last, 0)),
            OriginFact::English { key } => self
                .english
                .get(key)
                .map(|entry| (entry.uses, entry.last, entry.confirmations)),
            OriginFact::Transition { previous, next } => self
                .transitions
                .get(previous)?
                .get(next)
                .map(|memory| (memory.uses, memory.last, 0)),
            OriginFact::Group { index } => self
                .typing
                .groups
                .get(*index)
                .map(|habit| (habit.stat.count, habit.stat.ts, 0)),
            OriginFact::Literal { key, action } => self
                .typing
                .literal
                .get(&(key.clone(), action.clone()))
                .map(|stat| (stat.count, stat.ts, 0)),
            OriginFact::Pinned { key } => self.pinned.get(key).map(|_| (1, 0, 0)),
        }
    }

    fn import_word(&mut self, key: &str, word: &str, memory: Memory, miss: Option<u64>) -> bool {
        if key.is_empty() || word.is_empty() {
            return false;
        }
        let new_key = !self.words.contains_key(key);
        let entries = self.words.entry(key.to_string()).or_default();
        match entries.iter_mut().find(|e| e.word == word) {
            Some(entry) => {
                let old = (entry.memory.last, entry.memory.uses);
                absorb(&mut entry.memory, memory);
                if (entry.memory.last, entry.memory.uses) != old {
                    entry.fragment_contexts = None;
                }
                entry.miss = entry.miss.max(miss);
            }
            None => {
                entries.push(WordEntry {
                    word: word.to_string(),
                    memory,
                    miss,
                    corrected: Corrected::default(),
                    fragment_contexts: None,
                });
                self.count += 1;
            }
        }
        if new_key {
            self.index_key(key);
        }
        if self
            .word_keys
            .get(word)
            .is_none_or(|old| old.len() < key.len())
        {
            self.word_keys.insert(word.to_string(), key.to_string());
        }
        true
    }
}

/// 解析 `次数`/`时刻` 一类无符号整数对;坏行整行跳过。
fn parse_uint_pair(count: &str, stamp: &str) -> Option<(u32, u64)> {
    Some((count.parse().ok()?, stamp.parse().ok()?))
}

/// 一行 TSV 对应的来源事实。只含键与词面,不产生任何正文副本。
fn origin_facts(fields: &[&str]) -> Vec<OriginFact> {
    match *fields {
        ["w" | "f" | "x", key, word, ..] => vec![OriginFact::Word {
            key: key.to_string(),
            word: word.to_string(),
        }],
        ["r", typed, word, ..] => vec![OriginFact::Raw {
            typed: typed.to_string(),
            word: word.to_string(),
        }],
        ["t", previous, next, ..] => vec![OriginFact::Transition {
            previous: previous.to_string(),
            next: next.to_string(),
        }],
        ["g", name, ..] => FUZZY_GROUPS
            .iter()
            .position(|group| *group == name)
            .map(|index| OriginFact::Group { index })
            .into_iter()
            .collect(),
        ["a", key, action, ..] => vec![OriginFact::Literal {
            key: key.to_string(),
            action: action.to_string(),
        }],
        ["e", key, ..] => vec![OriginFact::English {
            key: key.to_string(),
        }],
        // 置顶来自用户手工动作;旧档案里的置顶同样来源不明,未登记就
        // 不可导出。
        ["p", key, _, ..] => vec![OriginFact::Pinned {
            key: key.to_string(),
        }],
        _ => Vec::new(),
    }
}

/// 一条学习动作产生的来源事实;顺序与 `learn_action` 的实际写入一致。
fn action_facts(action: &LearningAction) -> Vec<OriginFact> {
    match action {
        LearningAction::Learn { key, word }
        | LearningAction::LearnFragment { key, word, .. }
        | LearningAction::Skip { key, word }
        | LearningAction::Mispick { key, word }
        | LearningAction::Correction { key, word } => vec![OriginFact::Word {
            key: key.clone(),
            word: word.clone(),
        }],
        LearningAction::LearnEnglish { word } => vec![OriginFact::English {
            key: word.to_ascii_lowercase(),
        }],
        LearningAction::LearnLiteral { key, action } => vec![OriginFact::Literal {
            key: key.clone(),
            action: action.clone(),
        }],
        LearningAction::LearnGroups { mask, .. } => (0..u8::BITS as usize)
            .filter(|index| mask & (1 << index) != 0)
            .map(|index| OriginFact::Group { index })
            .collect(),
        LearningAction::LearnTransitions { previous, words } => match previous {
            Some(previous) => words
                .iter()
                .map(|next| OriginFact::Transition {
                    previous: previous.clone(),
                    next: next.clone(),
                })
                .collect(),
            None => words
                .windows(2)
                .map(|pair| OriginFact::Transition {
                    previous: pair[0].clone(),
                    next: pair[1].clone(),
                })
                .collect(),
        },
        LearningAction::LearnRaw { typed, word, .. } => vec![OriginFact::Raw {
            typed: typed.clone(),
            word: word.clone(),
        }],
        LearningAction::RememberPick { .. } => Vec::new(),
    }
}

/// 解析 `r`/`g` 记录里的左邻串:两字一项,`*` 表示句首。
fn parse_scope(encoded: &str) -> Option<BTreeSet<Option<[char; 2]>>> {
    let mut scope = BTreeSet::new();
    let mut chars = encoded.chars();
    while let Some(first) = chars.next() {
        if first == '*' {
            scope.insert(None);
            continue;
        }
        let second = chars.next()?;
        if !is_context_han(first) || !is_context_han(second) {
            return None;
        }
        scope.insert(Some([first, second]));
    }
    Some(scope)
}

/// 解析一条记忆;次数、稳定度或时刻不合法时返回 `None`。
fn memory(uses: &str, stability: &str, last: &str) -> Option<Memory> {
    let memory = Memory {
        uses: uses.parse().ok()?,
        stability: stability.parse().ok()?,
        last: last.parse().ok()?,
    };
    (memory.stability.is_finite() && memory.stability > 0.0).then_some(memory)
}

/// 同一条记忆取较新的那份:最近使用时刻晚的优先,时刻相同取次数多的。
fn absorb(slot: &mut Memory, incoming: Memory) {
    if (incoming.last, incoming.uses) > (slot.last, slot.uses) {
        *slot = incoming;
    }
}

/// 按键排序后的一张表;导出的行顺序由此固定,与插入顺序无关。
fn in_key_order<K: Ord, V>(map: &HashMap<K, V>) -> Vec<(&K, &V)> {
    let mut items: Vec<(&K, &V)> = map.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    items
}

#[cfg(test)]
#[path = "user_io_tests.rs"]
mod tests;

#[cfg(test)]
mod pkg17_origin_tests {
    use super::*;
    use crate::commit_intent::{CommitExecutionMode, LearningAction, LearningDelta};
    use crate::user::set_sim_now;
    use std::sync::{Mutex as StdMutex, MutexGuard};

    const NOW: u64 = 1_900_000_000;

    /// 来源账本只属于各实例;这些用例仍串行,避免模拟时钟与全局诊断状态
    /// 互相干扰。
    static SERIAL: StdMutex<()> = StdMutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn learn(key: &str, word: &str) -> LearningAction {
        LearningAction::Learn {
            key: key.into(),
            word: word.into(),
        }
    }

    #[test]
    fn auto_evidence_is_hidden_from_the_plaintext_export() {
        let _serial = serial();
        set_sim_now(NOW);
        let mut user = UserDict::new();
        let action = learn("zd17", "自动词甲");
        user.learn_action(&action);
        user.mark_action_origin(&action, EntrySource::Auto);
        assert!(user.export().is_empty(), "自动证据绝不能出现在明文导出里");
        assert!(
            user.export_everything().contains("自动词甲"),
            "自动证据仍须留在内存投影里参与排名"
        );
        // 显式写入推进了同一条记录:导出恢复。
        user.learn("zd17", "自动词甲");
        assert!(user.export().contains("自动词甲"), "手工证据必须可导出");
        set_sim_now(0);
    }

    #[test]
    fn explicit_import_upgrades_an_auto_record_to_manual() {
        let _serial = serial();
        set_sim_now(NOW);
        let mut user = UserDict::new();
        let action = learn("zd18", "自动词乙");
        user.learn_action(&action);
        user.mark_action_origin(&action, EntrySource::Auto);
        assert!(user.export().is_empty());
        // 用户显式导入同一事实:来源账本被清掉。
        user.import("w\tzd18\t自动词乙\t1\t1\t100\t0\n");
        assert!(user.export().contains("自动词乙"));
        set_sim_now(0);
    }

    #[test]
    fn origin_ledger_is_instance_local_for_the_same_fact() {
        let _serial = serial();
        set_sim_now(NOW);
        // 实例 A:同一事实登记为自动证据,频次 1。
        let mut auto = UserDict::new();
        let action = learn("zd30", "同事实词");
        auto.learn_action(&action);
        auto.mark_action_origin(&action, EntrySource::Auto);
        assert!(auto.export().is_empty());

        // 实例 B:同一事实是显式手工词条,频次 5。全局账本会让 A 的标记
        // 影响 B(或反向解锁 A);实例账本必须互不影响。
        let mut manual = UserDict::new();
        manual.import("w\tzd30\t同事实词\t5\t1\t100\t0\n");
        assert!(manual.export().contains("w\tzd30\t同事实词\t5\t1\t100\t0"));
        assert!(auto.export().is_empty(), "B 的手工写入不得解锁 A");
        assert_eq!(auto.origin_summary().auto, 1);
        assert_eq!(manual.origin_summary().auto, 0);
        assert!(manual.origin_summary().marks >= 1);
        set_sim_now(0);
    }

    #[test]
    fn unknown_source_facts_are_hidden_once_the_instance_starts_isolating() {
        let _serial = serial();
        set_sim_now(NOW);
        let mut user = UserDict::new();
        // 隔离开始前已有的直接写入是显式管理维护,先固化保留。
        user.learn("zd31", "已维护词");
        let report = user.import_legacy_quarantined("w\tzd32\t旧档丙\t1\t1\t100\t0\n");
        assert_eq!(report.records, 1);
        assert!(user.export().contains("已维护词"));
        assert!(!user.export().contains("旧档丙"));
        // 隔离开始后才出现、又没有登记来源的事实默认不可导出。
        user.learn("zd33", "未知词");
        assert!(!user.export().contains("未知词"), "未知来源默认不可导出");
        // 显式导入同一事实后,它重新成为手工证据。
        user.import("w\tzd33\t未知词\t1\t1\t1900000000\t0\n");
        assert!(user.export().contains("未知词"));
        set_sim_now(0);
    }

    #[test]
    fn correction_and_fragment_lines_of_an_auto_word_stay_hidden() {
        let _serial = serial();
        set_sim_now(NOW);
        let mut user = UserDict::new();
        let action = LearningAction::LearnFragment {
            key: "zd19".into(),
            word: "自动词丙".into(),
            scope: Some(['今', '天']),
        };
        user.learn_action(&action);
        user.mark_action_origin(&action, EntrySource::Auto);
        let correction = LearningAction::Correction {
            key: "zd19".into(),
            word: "自动词丙".into(),
        };
        user.learn_action(&correction);
        user.mark_action_origin(&correction, EntrySource::Auto);
        let text = user.export_everything();
        assert!(text.contains("w\tzd19\t自动词丙"), "{text}");
        assert!(text.contains("\nx\tzd19\t自动词丙"), "{text}");
        assert!(text.contains("\nf\tzd19\t自动词丙"), "{text}");
        assert!(user.export().is_empty(), "x/f 行必须与 w 行一起被过滤");
        set_sim_now(0);
    }

    #[test]
    fn a_source_less_legacy_profile_is_isolated_and_only_adoptable() {
        let _serial = serial();
        set_sim_now(NOW);
        let mut user = UserDict::new();
        let report = user.import_legacy_quarantined(
            "w\tzd20\t旧档甲\t3\t1\t100\t0\nr\tzd20\t旧档甲\t2\t1\t100\n",
        );
        assert_eq!(report.records, 2);
        assert!(report.quarantined());
        assert!(user.export().is_empty(), "旧档案不得被自动改写成显式");
        assert!(user.export_everything().contains("旧档甲"));
        assert_eq!(user.legacy_quarantined(), 2);
        assert_eq!(user.adopt_legacy_entries(), 2);
        assert!(user.export().contains("旧档甲"), "显式迁移后才可导出");
        assert_eq!(user.legacy_quarantined(), 0);
        set_sim_now(0);
    }

    #[test]
    fn a_full_origin_ledger_refuses_auto_evidence_instead_of_leaking_it() {
        let _serial = serial();
        // 账本容量语义在本地实例上验证:全局账本被所有测试共享,不在这里填满。
        let mut index = OriginIndex::new();
        for slot in 0..MAX_ORIGIN_MARKS {
            assert!(index.mark(
                OriginFact::Word {
                    key: format!("cap{slot}"),
                    word: format!("容{slot}"),
                },
                OriginMark {
                    source: EntrySource::Auto,
                    uses: 1,
                    last: 1,
                    aux: 0,
                },
            ));
        }
        let overflow = OriginFact::Word {
            key: "cap-overflow".into(),
            word: "溢出自动词".into(),
        };
        assert!(!index.mark(
            overflow.clone(),
            OriginMark {
                source: EntrySource::Auto,
                uses: 1,
                last: 1,
                aux: 0,
            },
        ));
        assert_eq!(index.overflow, 1);
        assert!(index.hidden(&overflow, 1, 1, 0), "没有来源标记默认不可导出");

        // 生产路径:写入之前先确认能登记来源,拒绝时整条不学。
        set_sim_now(NOW);
        let mut user = UserDict::new();
        let action = learn("zd21", "自动词丁");
        assert!(user.origin_admits(&action));
        user.learn_action(&action);
        user.mark_action_origin(&action, EntrySource::Auto);
        assert!(user.export().is_empty());
        assert!(user.origin_summary().auto >= 1);
        assert!(user.origin_summary().marks <= MAX_ORIGIN_MARKS);
        set_sim_now(0);
    }

    #[test]
    fn entry_source_policy_is_explicit() {
        let _serial = serial();
        assert!(EntrySource::Manual.is_exportable());
        assert!(!EntrySource::Auto.is_exportable());
        assert!(!EntrySource::Legacy.is_exportable());
        assert_eq!(EntrySource::Manual.as_str(), "manual");
        assert_eq!(EntrySource::Auto.as_str(), "auto");
        assert_eq!(EntrySource::Legacy.as_str(), "legacy");
        // 生产模式按证据分层;兼容模式保持旧行为。
        let intent = |proof: crate::IntentProof| crate::CommitIntent {
            commit_id: crate::CommitId {
                instance: 1,
                counter: 1,
            },
            composition_id: crate::CompositionId {
                instance: 1,
                counter: 1,
            },
            ordinal: 1,
            publication_revision: crate::PublicationRevision(1),
            pool_revision: lueying_ranking::PoolRevision(1),
            candidate_id: lueying_ranking::CandidateId(0),
            scheme: "full",
            raw_span: (0, 2),
            consumed_range: (0, 2),
            canonical_text: "你".into(),
            committed_text: "你".into(),
            learn_policy: lueying_ranking::LearnPolicy::default(),
            intent_proof: proof,
            scope: String::new(),
            privacy_generation: 0,
            selection: None,
            learning_delta: LearningDelta::new(),
        };
        let auto = intent(crate::IntentProof::AutoCommit);
        let explicit = intent(crate::IntentProof::ExplicitSelection);
        assert_eq!(
            auto.learning_source(CommitExecutionMode::DeferredAckExplicitOnly),
            EntrySource::Auto
        );
        assert_eq!(
            explicit.learning_source(CommitExecutionMode::DeferredAckExplicitOnly),
            EntrySource::Manual
        );
        assert_eq!(
            auto.learning_source(CommitExecutionMode::DeferredAck),
            EntrySource::Manual,
            "兼容模式必须逐条等价旧行为"
        );
        assert_eq!(
            auto.learning_source(CommitExecutionMode::Immediate),
            EntrySource::Manual
        );
    }
}
