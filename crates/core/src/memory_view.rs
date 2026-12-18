//! 旧个人词库与新只读记忆索引的统一视图(规格 4.12 / 7.4 T11)。
//!
//! 每次重算只调用一次 [`Engine::memory_view`],拿到一份权限、旧词库句柄和
//! 两个 `Arc` 快照。视图内部不再加锁,也不逐候选读取全局状态。
//!
//! 三道门按顺序收紧:
//!
//! 1. `access.can_expose == false`(`Private` / `Unknown` / 显式禁读):
//!    旧词库返回进程内共享的空词库,新索引快照全部返回 `None`。
//! 2. `expose_new_memory == false`(默认):新索引查询一律返回空,旧词库
//!    行为不变;引擎候选、顺序与分数保持改动前逐比特一致。
//! 3. 两道门都打开:提供词、原串、词序与整句确认的有界确定性查询,并对
//!    全局/分域同一条事实做去重融合。不能证明来源独立时只取最大值。
//!
//! T11 只提供读取接口,不把新索引接进 `recompute`;真正排序接入留给
//! T13/T17,避免在本任务里改变任何既有名次或分数。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lueying_memory::event::MemoryRevision;
use lueying_memory::index::{
    MAX_NEXT_PER_PREV, MAX_RAW_PER_KEY, MAX_WHOLE_CONFIRMATIONS_PER_KEY, MAX_WORDS_PER_KEY,
    MemoryIndex,
};
use lueying_memory::retention;

use crate::state;
use crate::{Engine, MemoryAccess, SharedUser};

/// 一次重算使用的不可变记忆视图。
///
/// 字段在构造后不再变化;克隆只复制 `Arc` 与 `Copy` 标量,适合在解码器、
/// 候选装配与模块之间传递。
#[derive(Clone)]
pub struct MemoryView {
    access: MemoryAccess,
    legacy_user: SharedUser,
    global_snapshot: Option<Arc<MemoryIndex>>,
    domain_snapshot: Option<Arc<MemoryIndex>>,
    memory_revision: MemoryRevision,
    revocation_generation: u64,
    expose_new_memory: bool,
    /// 已发布的可见代。删/撤/清空后单调推进;旧代视图不再算新。
    visible_generation: u64,
    /// 与索引槽共享的可见代令牌。持有旧视图的在途帧即使没换快照,
    /// 也能在下一次查询前看到撤回已经推进了代次。
    visible_generation_token: Arc<AtomicU64>,
    /// 该代已经整体撤回:即使快照仍被在途帧持有,查询也必须立即为空。
    withdrawn: bool,
}

impl MemoryView {
    /// 本次求值后的有效权限。
    pub fn access(&self) -> MemoryAccess {
        self.access
    }

    /// 本次重算可读的旧个人词库。
    ///
    /// 无权暴露个人数据时返回进程内共享的空词库,而不是调用方原来的词库;
    /// 这样解码、置顶、原串记忆与联想都自然得到零个人命中。
    pub fn legacy_user(&self) -> SharedUser {
        if self.access.can_expose {
            Arc::clone(&self.legacy_user)
        } else {
            state::empty_user()
        }
    }

    /// 全局只读记忆索引;权限关闭或功能未启用时为 `None`。
    pub fn global_snapshot(&self) -> Option<&MemoryIndex> {
        if self.new_memory_enabled() {
            self.global_snapshot.as_deref()
        } else {
            None
        }
    }

    /// 分域只读记忆索引;权限关闭或功能未启用时为 `None`。
    pub fn domain_snapshot(&self) -> Option<&MemoryIndex> {
        if self.new_memory_enabled() {
            self.domain_snapshot.as_deref()
        } else {
            None
        }
    }

    /// 这份视图对应的索引修订号。
    pub fn memory_revision(&self) -> MemoryRevision {
        self.memory_revision
    }

    /// 撤回/隐私代次;旧代次的视图必须被调用方丢弃。
    pub fn revocation_generation(&self) -> u64 {
        self.revocation_generation
    }

    /// 已发布的可见代。撤回/删除/清空请求在调用线程同步推进它。
    pub fn visible_generation(&self) -> u64 {
        self.visible_generation
    }

    /// 这一代是否已经整体撤回。撤回后 0 ns 不可见:不读快照、不查新索引。
    ///
    /// 视图创建后如果索引槽推进了可见代,旧视图也一律视为已撤回:
    /// 不能因为调用方手里还持有旧 `Arc` 就继续暴露旧代。
    pub fn withdrawn(&self) -> bool {
        self.withdrawn || !self.generation_is_current()
    }

    /// 视图代次是否仍是索引槽的当前代。热路径只做一次 Acquire 原子读。
    pub fn generation_is_current(&self) -> bool {
        self.visible_generation >= self.visible_generation_token.load(Ordering::Acquire)
    }

    /// 新记忆索引是否被允许暴露。默认 `false`。
    pub fn expose_new_memory(&self) -> bool {
        self.expose_new_memory
    }

    /// 两道门都打开时才会真正查询新索引。
    ///
    /// 已经整体撤回的可见代不再算新:这是撤回即时生效的最后一道闸门,
    /// 不依赖后台落盘、也不依赖调用方及时换快照。
    pub fn new_memory_enabled(&self) -> bool {
        self.access.can_expose
            && self.expose_new_memory
            && !self.withdrawn
            && self.generation_is_current()
    }

    /// 学习键下的融合词条;最多 [`MAX_WORDS_PER_KEY`] 条。
    ///
    /// 排序:收益降序,同分按词面字典序。未命中返回空 `Vec`,不分配字符串。
    pub fn query_words(
        &self,
        key: &str,
        now_secs: u64,
        correction_half_life_days: f64,
    ) -> Vec<FusedWord<'_>> {
        if !self.new_memory_enabled() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(index) = self.global_snapshot.as_deref() {
            out.extend(index.words(key).iter().map(|entry| FusedWord {
                word: &entry.word,
                gain: entry.total_level(now_secs, correction_half_life_days),
                in_global: true,
                in_domain: false,
            }));
        }
        if let Some(index) = self.domain_snapshot.as_deref() {
            out.extend(index.words(key).iter().map(|entry| FusedWord {
                word: &entry.word,
                gain: entry.total_level(now_secs, correction_half_life_days),
                in_global: false,
                in_domain: true,
            }));
        }
        fuse_entries(
            &mut out,
            |entry| entry.word,
            |entry| entry.gain,
            MAX_WORDS_PER_KEY,
            |earlier, later| {
                earlier.gain = retention::fuse_scope_gain_unproven(earlier.gain, later.gain);
                earlier.in_global |= later.in_global;
                earlier.in_domain |= later.in_domain;
            },
        );
        out
    }

    /// 原串下的融合记忆条;最多 [`MAX_RAW_PER_KEY`] 条。
    pub fn query_raw(&self, raw: &str, now_secs: u64) -> Vec<FusedRaw<'_>> {
        if !self.new_memory_enabled() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(index) = self.global_snapshot.as_deref() {
            out.extend(index.raw_memories(raw).iter().map(|entry| FusedRaw {
                word: &entry.word,
                gain: entry.level(now_secs),
                in_global: true,
                in_domain: false,
            }));
        }
        if let Some(index) = self.domain_snapshot.as_deref() {
            out.extend(index.raw_memories(raw).iter().map(|entry| FusedRaw {
                word: &entry.word,
                gain: entry.level(now_secs),
                in_global: false,
                in_domain: true,
            }));
        }
        fuse_entries(
            &mut out,
            |entry| entry.word,
            |entry| entry.gain,
            MAX_RAW_PER_KEY,
            |earlier, later| {
                earlier.gain = retention::fuse_scope_gain_unproven(earlier.gain, later.gain);
                earlier.in_global |= later.in_global;
                earlier.in_domain |= later.in_domain;
            },
        );
        out
    }

    /// 前词联想;最多 [`MAX_NEXT_PER_PREV`] 条。
    pub fn query_next(&self, prev: &str, now_secs: u64) -> Vec<FusedTransition<'_>> {
        if !self.new_memory_enabled() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(index) = self.global_snapshot.as_deref() {
            out.extend(index.next_words(prev).map(|entry| FusedTransition {
                next: &entry.next,
                gain: entry.level(now_secs),
                in_global: true,
                in_domain: false,
            }));
        }
        if let Some(index) = self.domain_snapshot.as_deref() {
            out.extend(index.next_words(prev).map(|entry| FusedTransition {
                next: &entry.next,
                gain: entry.level(now_secs),
                in_global: false,
                in_domain: true,
            }));
        }
        fuse_entries(
            &mut out,
            |entry| entry.next,
            |entry| entry.gain,
            MAX_NEXT_PER_PREV,
            |earlier, later| {
                earlier.gain = retention::fuse_scope_gain_unproven(earlier.gain, later.gain);
                earlier.in_global |= later.in_global;
                earlier.in_domain |= later.in_domain;
            },
        );
        out
    }

    /// 学习键下的显式整句确认;最多 [`MAX_WHOLE_CONFIRMATIONS_PER_KEY`] 条。
    ///
    /// 整句只统计自己的确认次数,不读取任何子词使用次数;同一整句同时出现在
    /// 全局与分域时取最大值,不把两次确认相加。
    pub fn query_whole(&self, key: &str) -> Vec<FusedWhole<'_>> {
        if !self.new_memory_enabled() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(index) = self.global_snapshot.as_deref() {
            out.extend(
                index
                    .whole_confirmations(key)
                    .iter()
                    .map(|entry| FusedWhole {
                        text: &entry.text,
                        confirmations: entry.confirmations,
                        gain: f64::from(entry.confirmations),
                        in_global: true,
                        in_domain: false,
                    }),
            );
        }
        if let Some(index) = self.domain_snapshot.as_deref() {
            out.extend(
                index
                    .whole_confirmations(key)
                    .iter()
                    .map(|entry| FusedWhole {
                        text: &entry.text,
                        confirmations: entry.confirmations,
                        gain: f64::from(entry.confirmations),
                        in_global: false,
                        in_domain: true,
                    }),
            );
        }
        fuse_entries(
            &mut out,
            |entry| entry.text,
            |entry| entry.gain,
            MAX_WHOLE_CONFIRMATIONS_PER_KEY,
            |earlier, later| {
                earlier.confirmations = earlier.confirmations.max(later.confirmations);
                earlier.gain = retention::fuse_scope_gain_unproven(earlier.gain, later.gain);
                earlier.in_global |= later.in_global;
                earlier.in_domain |= later.in_domain;
            },
        );
        out
    }
}

/// 融合后的词条。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusedWord<'a> {
    pub word: &'a str,
    pub gain: f64,
    pub in_global: bool,
    pub in_domain: bool,
}

/// 融合后的原串记忆条。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusedRaw<'a> {
    pub word: &'a str,
    pub gain: f64,
    pub in_global: bool,
    pub in_domain: bool,
}

/// 融合后的词序联想。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusedTransition<'a> {
    pub next: &'a str,
    pub gain: f64,
    pub in_global: bool,
    pub in_domain: bool,
}

/// 融合后的显式整句确认。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusedWhole<'a> {
    pub text: &'a str,
    pub confirmations: u32,
    pub gain: f64,
    pub in_global: bool,
    pub in_domain: bool,
}

/// 合并同一文本的两份来源收益,再按收益/字典序截断。
fn fuse_entries<T, FText, FGain, FMerge>(
    entries: &mut Vec<T>,
    text: FText,
    gain: FGain,
    cap: usize,
    mut merge: FMerge,
) where
    FText: for<'a> Fn(&'a T) -> &'a str,
    FGain: Fn(&T) -> f64,
    FMerge: FnMut(&mut T, &T),
{
    if entries.is_empty() {
        return;
    }
    entries.sort_by(|left, right| text(left).cmp(text(right)));

    let mut write = 0;
    for read in 0..entries.len() {
        if write > 0 && text(&entries[write - 1]) == text(&entries[read]) {
            let (earlier, later) = entries.split_at_mut(read);
            merge(&mut earlier[write - 1], &later[0]);
        } else {
            entries.swap(write, read);
            write += 1;
        }
    }
    entries.truncate(write);
    entries.sort_by(|left, right| {
        gain(right)
            .total_cmp(&gain(left))
            .then_with(|| text(left).cmp(text(right)))
    });
    entries.truncate(cap);
}

/// 引擎内的只读记忆索引快照槽。
///
/// 后台整理完成后整份替换;旧 `Arc` 仍可被正在重算的视图安全读取。
/// 热路径只读这里,不拿全局写锁。
#[derive(Debug, Default)]
pub(crate) struct MemorySnapshotSlot {
    global: Option<Arc<MemoryIndex>>,
    domain: Option<Arc<MemoryIndex>>,
    revision: MemoryRevision,
    /// 已安装的可见代。撤回/删除/清空后单调推进。
    ///
    /// 用共享原子令牌而不是裸 `u64`:已经发布出去的 [`MemoryView`] 也持有
    /// 同一个令牌,撤回在写侧推进后,旧视图的下一次查询立即失效。
    visible_generation: Arc<AtomicU64>,
    /// 当前代已整体撤回:读侧立即不可见。
    withdrawn: bool,
}

impl MemorySnapshotSlot {
    /// 安装一份新快照,并保证修订号严格前进。
    ///
    /// 调用方给的修订号更新时直接采用;不新时(重复安装、旧代次回放)
    /// 从当前值前进一格,避免指纹相同的旧快照被误认为新版本。
    pub(crate) fn replace(
        &mut self,
        global: Option<Arc<MemoryIndex>>,
        domain: Option<Arc<MemoryIndex>>,
        requested: MemoryRevision,
    ) -> MemoryRevision {
        let generation = self.visible_generation();
        self.replace_at(global, domain, requested, generation)
    }

    /// 带可见代的安装。旧代次安装不倒退;新代次安装解除撤回状态。
    pub(crate) fn replace_at(
        &mut self,
        global: Option<Arc<MemoryIndex>>,
        domain: Option<Arc<MemoryIndex>>,
        requested: MemoryRevision,
        visible_generation: u64,
    ) -> MemoryRevision {
        let current = self.visible_generation();
        // 旧代次安装绝不覆盖当前投影:否则当前代会读到一份属于旧代的
        // 快照,形成「已撤回代复活」的窗口。修订号也不倒退。
        if visible_generation < current {
            return self.revision;
        }
        if visible_generation > current {
            self.visible_generation
                .store(visible_generation, Ordering::Release);
            self.withdrawn = false;
        }
        let revision = if requested > self.revision {
            requested
        } else {
            self.revision.next()
        };
        self.global = global;
        self.domain = domain;
        self.revision = revision;
        revision
    }

    /// 同步撤回当前可见代:立即清掉快照并标成撤回。
    ///
    /// 返回实际生效的可见代(保证严格大于旧代)。它不等待任何后台落盘,
    /// 也不依赖调用方重装快照。
    pub(crate) fn withdraw(&mut self, requested_generation: u64) -> u64 {
        let current = self.visible_generation();
        let generation = requested_generation.max(current.saturating_add(1));
        self.visible_generation.store(generation, Ordering::Release);
        self.withdrawn = true;
        self.global = None;
        self.domain = None;
        self.revision = self.revision.next();
        generation
    }

    /// 当前已安装的可见代。
    pub(crate) fn visible_generation(&self) -> u64 {
        self.visible_generation.load(Ordering::Acquire)
    }
}

impl Engine {
    /// 获取本次重算的只读记忆视图。
    ///
    /// 只克隆 `Arc` 与 `Copy` 标量,不读全局词库锁,也不逐候选重建视图。
    /// 新记忆开关默认关闭,因此不安装快照时所有新查询都是空结果。
    pub fn memory_view(&self) -> MemoryView {
        // 权限关闭时视图不保留任何个人索引句柄。
        let snapshots_visible = self.access.can_expose;
        MemoryView {
            access: self.access,
            // 无权暴露个人数据时直接持有共享空词库,视图本身也不保留旧词库句柄。
            legacy_user: self.effective_user_for_read(),
            global_snapshot: if snapshots_visible {
                self.memory_snapshots.global.clone()
            } else {
                None
            },
            domain_snapshot: if snapshots_visible {
                self.memory_snapshots.domain.clone()
            } else {
                None
            },
            memory_revision: self.memory_snapshots.revision,
            revocation_generation: self.access.privacy_generation,
            expose_new_memory: self.expose_new_memory,
            visible_generation: self.memory_snapshots.visible_generation(),
            visible_generation_token: Arc::clone(&self.memory_snapshots.visible_generation),
            withdrawn: self.memory_snapshots.withdrawn,
        }
    }

    /// 已安装个人记忆快照的可见代。
    pub fn memory_visible_generation(&self) -> u64 {
        self.memory_snapshots.visible_generation()
    }

    /// 当前已安装的个人记忆快照是否已被整体撤回。
    pub fn memory_visible_withdrawn(&self) -> bool {
        self.memory_snapshots.withdrawn
    }

    /// 只读读屏障:当前索引槽的可见代与修订号。
    ///
    /// 供接入层在每次重算前一次性读取;不分配、不查询索引,也不拿写锁。
    pub fn memory_read_stamp(&self) -> (u64, MemoryRevision, bool) {
        (
            self.memory_snapshots.visible_generation(),
            self.memory_snapshots.revision,
            self.memory_snapshots.withdrawn,
        )
    }

    /// 原子替换全局/分域只读索引快照,返回实际生效的修订号。
    ///
    /// 替换只影响下一次合法重算;已经发布的候选不会被主动改写。
    pub fn set_memory_snapshots(
        &mut self,
        global: Option<Arc<MemoryIndex>>,
        domain: Option<Arc<MemoryIndex>>,
        revision: MemoryRevision,
    ) -> MemoryRevision {
        self.memory_snapshots.replace(global, domain, revision)
    }

    /// 带可见代的原子替换。
    ///
    /// 后台整理只在新代次上发布;旧代次安装不会倒退可见代,也不会把已撤回
    /// 的代次重新变成可见。
    pub fn set_memory_snapshots_at_generation(
        &mut self,
        global: Option<Arc<MemoryIndex>>,
        domain: Option<Arc<MemoryIndex>>,
        revision: MemoryRevision,
        visible_generation: u64,
    ) -> MemoryRevision {
        self.memory_snapshots
            .replace_at(global, domain, revision, visible_generation)
    }

    /// 在调用线程同步撤回当前可见代:立即 0 可见,不等后台落盘。
    ///
    /// 返回实际生效的可见代。已经发布出去的在途帧即使仍持有旧 `Arc`,
    /// 下一次 `memory_view()` 也已经读到撤回后的代。
    pub fn withdraw_memory_visible(&mut self, visible_generation: u64) -> u64 {
        self.memory_snapshots.withdraw(visible_generation)
    }

    /// 打开或关闭新记忆索引的读取。默认关闭。
    ///
    /// T11 只影响 [`Self::memory_view`] 的查询结果,不接入 `recompute`;
    /// 因此无论开关如何,现有候选排序与分数都不变。
    pub fn set_expose_new_memory(&mut self, enabled: bool) {
        self.expose_new_memory = enabled;
    }

    /// 新记忆索引读取开关当前是否打开。
    pub fn expose_new_memory(&self) -> bool {
        self.expose_new_memory
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lueying_dict::Dictionary;
    use lueying_memory::event::{MemoryRevision, MemoryScope, ScopeId};
    use lueying_memory::index::{
        MAX_WORDS_PER_KEY, MemoryIndexBuilder, RawMemory, SourceFingerprint, TransitionMemory,
        WholeConfirmation, WordMemory,
    };

    use crate::user::set_sim_now;
    use crate::{Config, Engine, Key, MemoryAccess, PrivacyState};

    const NOW: u64 = 1_800_000_000;
    const WORDS: &str = "\
你\t100000\tni
尼\t40000\tni
妮\t30000\tni
泥\t20000\tni
好\t100000\thao
";

    pub(super) fn engine() -> Engine {
        let (dict, bad) = Dictionary::from_text(WORDS);
        assert_eq!(bad, 0);
        set_sim_now(NOW);
        Engine::new(Arc::new(dict), Config::default())
    }

    fn type_in(engine: &mut Engine, raw: &str) {
        for ch in raw.chars() {
            let key = if ch == '\'' {
                Key::Punct(ch)
            } else {
                Key::Letter(ch)
            };
            assert!(engine.process(key).is_empty());
        }
    }

    fn candidate_bits(engine: &Engine) -> Vec<(String, u64)> {
        engine
            .candidates_detailed()
            .iter()
            .map(|candidate| (candidate.text.clone(), candidate.score.to_bits()))
            .collect()
    }

    pub(super) fn global_index() -> Arc<lueying_memory::index::MemoryIndex> {
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(11), MemoryScope::Global);
        builder
            .push_word(
                "ni",
                WordMemory::new("你", 4, 2.0, NOW).with_source(SourceFingerprint(1)),
            )
            .push_word("ni", WordMemory::new("妮", 2, 2.0, NOW))
            .push_raw("ni", RawMemory::new("你", 3, 2.0, NOW))
            .push_transition("你", TransitionMemory::new("好", 3, 2.0, NOW))
            .push_whole("ni'hao", WholeConfirmation::new("你好", 2, NOW));
        Arc::new(builder.build())
    }

    pub(super) fn domain_index() -> Arc<lueying_memory::index::MemoryIndex> {
        let mut builder =
            MemoryIndexBuilder::new(MemoryRevision(12), MemoryScope::Domain(ScopeId(7)));
        builder
            .push_word(
                "ni",
                WordMemory::new("你", 6, 2.0, NOW).with_source(SourceFingerprint(2)),
            )
            .push_word("ni", WordMemory::new("泥", 3, 2.0, NOW))
            .push_raw("ni", RawMemory::new("你", 5, 2.0, NOW))
            .push_transition("你", TransitionMemory::new("好", 4, 2.0, NOW))
            .push_whole("ni'hao", WholeConfirmation::new("你好", 3, NOW));
        Arc::new(builder.build())
    }

    #[test]
    fn private_unknown_and_denied_views_expose_nothing() {
        for privacy in [PrivacyState::Private, PrivacyState::Unknown] {
            let mut engine = engine();
            engine
                .user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .learn("ni", "你");
            engine.set_memory_snapshots(
                Some(global_index()),
                Some(domain_index()),
                MemoryRevision(9),
            );
            engine.set_expose_new_memory(true);
            engine.set_privacy_mode(privacy);

            let view = engine.memory_view();
            assert!(!view.access().can_expose, "{privacy:?}");
            assert!(view.global_snapshot().is_none(), "{privacy:?}");
            assert!(view.domain_snapshot().is_none(), "{privacy:?}");
            assert!(
                view.legacy_user()
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_empty(),
                "{privacy:?} 旧词库必须为空"
            );
            assert!(view.query_words("ni", NOW, 42.0).is_empty());
            assert!(view.query_raw("ni", NOW).is_empty());
            assert!(view.query_next("你", NOW).is_empty());
            assert!(view.query_whole("ni'hao").is_empty());
        }

        // 显式禁读(普通隐私状态,但 can_expose=false)同样全部封闭。
        let mut engine = engine();
        engine
            .user
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .learn("ni", "你");
        engine.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(9),
        );
        engine.set_expose_new_memory(true);
        engine.access = MemoryAccess::denied(PrivacyState::Normal, 4);
        let view = engine.memory_view();
        assert!(view.global_snapshot().is_none());
        assert!(view.domain_snapshot().is_none());
        assert!(
            view.legacy_user()
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        );
        assert!(view.query_words("ni", NOW, 42.0).is_empty());
        assert!(view.query_raw("ni", NOW).is_empty());
        assert!(view.query_next("你", NOW).is_empty());
        assert!(view.query_whole("ni'hao").is_empty());
    }

    #[test]
    fn disabled_new_memory_is_bit_identical_even_with_snapshots_installed() {
        let mut baseline = engine();
        let mut with_snapshot = engine();
        let mut exposed = engine();
        for engine in [&mut baseline, &mut with_snapshot, &mut exposed] {
            engine
                .user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .learn("ni", "你");
        }
        // 安装非空快照但保持默认关闭。
        with_snapshot.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(21),
        );
        assert!(!with_snapshot.expose_new_memory());
        // 第三份引擎打开新索引读取;T11 尚未接入 recompute,也必须等价。
        exposed.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(21),
        );
        exposed.set_expose_new_memory(true);

        type_in(&mut baseline, "ni");
        type_in(&mut with_snapshot, "ni");
        type_in(&mut exposed, "ni");

        let expected = candidate_bits(&baseline);
        assert!(!expected.is_empty(), "输入 ni 应有候选");
        assert_eq!(candidate_bits(&with_snapshot), expected);
        assert_eq!(candidate_bits(&exposed), expected);

        let view = with_snapshot.memory_view();
        assert!(!view.expose_new_memory());
        assert_eq!(
            view.legacy_user()
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .len(),
            1,
            "普通范围仍读到原来的旧词库"
        );
        assert!(view.query_words("ni", NOW, 42.0).is_empty());
        assert!(view.query_raw("ni", NOW).is_empty());
        assert!(view.query_next("你", NOW).is_empty());
        assert!(view.query_whole("ni'hao").is_empty());
    }

    #[test]
    fn exposed_new_memory_fuses_global_and_domain_without_double_counting() {
        let mut engine = engine();
        engine.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(9),
        );
        engine.set_expose_new_memory(true);
        let view = engine.memory_view();

        assert!(view.global_snapshot().is_some());
        assert!(view.domain_snapshot().is_some());
        assert_eq!(view.memory_revision(), MemoryRevision(9));

        let words = view.query_words("ni", NOW, 42.0);
        let surfaces: Vec<&str> = words.iter().map(|entry| entry.word).collect();
        assert_eq!(surfaces, ["你", "泥", "妮"], "收益降序,同分按字典序");
        // 全局 4 次、分域 6 次:同一事实只取最大值 5,不能相加成 8。
        assert_eq!(words[0].word, "你");
        assert_eq!(words[0].gain, 5.0);
        assert!(words[0].in_global && words[0].in_domain);
        assert_eq!(words[1].gain, 2.0);
        assert_eq!(words[2].gain, 1.0);
        // 重复查询结果完全一致,不依赖哈希表迭代顺序。
        assert_eq!(view.query_words("ni", NOW, 42.0), words);
        assert!(view.query_words("不存在", NOW, 42.0).is_empty());

        let raws = view.query_raw("ni", NOW);
        assert_eq!(raws[0].word, "你");
        assert_eq!(raws[0].gain, 4.0, "原串同样只取最大值");

        let nexts = view.query_next("你", NOW);
        assert_eq!(nexts[0].next, "好");
        assert_eq!(nexts[0].gain, 3.0);

        let wholes = view.query_whole("ni'hao");
        assert_eq!(wholes[0].text, "你好");
        assert_eq!(wholes[0].confirmations, 3, "整句确认取最大值");
        assert_eq!(wholes[0].gain, 3.0);
        assert!(view.query_whole("不存在").is_empty());
    }

    #[test]
    fn fused_queries_stay_bounded() {
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(3), MemoryScope::Global);
        for number in 0..40 {
            let text = format!("词{number:02}");
            builder
                .push_word("key", WordMemory::new(&text, 2, 2.0, NOW))
                .push_raw("key", RawMemory::new(&text, 2, 2.0, NOW))
                .push_transition("前", TransitionMemory::new(&text, 2, 2.0, NOW))
                .push_whole("key", WholeConfirmation::new(&text, 2, NOW));
        }
        let mut engine = engine();
        engine.set_memory_snapshots(Some(Arc::new(builder.build())), None, MemoryRevision(3));
        engine.set_expose_new_memory(true);
        let view = engine.memory_view();

        assert_eq!(view.query_words("key", NOW, 42.0).len(), MAX_WORDS_PER_KEY);
        assert_eq!(
            view.query_raw("key", NOW).len(),
            lueying_memory::index::MAX_RAW_PER_KEY
        );
        assert_eq!(
            view.query_next("前", NOW).len(),
            lueying_memory::index::MAX_NEXT_PER_PREV
        );
        assert_eq!(
            view.query_whole("key").len(),
            lueying_memory::index::MAX_WHOLE_CONFIRMATIONS_PER_KEY
        );
    }

    #[test]
    fn replacing_snapshots_advances_revision_monotonically() {
        let mut engine = engine();
        assert_eq!(engine.memory_view().memory_revision(), MemoryRevision(0));

        assert_eq!(
            engine.set_memory_snapshots(None, None, MemoryRevision(5)),
            MemoryRevision(5)
        );
        assert_eq!(engine.memory_view().memory_revision(), MemoryRevision(5));

        // 相同或更旧的修订号不得让快照看起来倒退。
        assert_eq!(
            engine.set_memory_snapshots(None, None, MemoryRevision(5)),
            MemoryRevision(6)
        );
        assert_eq!(
            engine.set_memory_snapshots(None, None, MemoryRevision(2)),
            MemoryRevision(7)
        );

        engine.set_expose_new_memory(true);
        assert!(engine.expose_new_memory());
        engine.set_expose_new_memory(false);
        assert!(!engine.expose_new_memory());
    }
}

#[cfg(test)]
mod pkg17_visible_generation_tests {
    use super::tests::{domain_index, engine, global_index};
    use super::*;

    #[test]
    fn withdrawing_the_visible_generation_makes_queries_immediately_empty() {
        let mut engine = engine();
        engine.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(9),
        );
        engine.set_expose_new_memory(true);
        let held_view = engine.memory_view();
        assert!(
            !engine
                .memory_view()
                .query_words("ni", 1_800_000_000, 42.0)
                .is_empty()
        );

        let generation = engine.withdraw_memory_visible(3);
        assert_eq!(generation, 3);
        let view = engine.memory_view();
        assert!(view.withdrawn());
        assert!(!view.new_memory_enabled());
        assert_eq!(view.visible_generation(), 3);
        assert!(view.query_words("ni", 1_800_000_000, 42.0).is_empty());
        assert!(view.query_raw("ni", 1_800_000_000).is_empty());
        assert!(view.query_next("你", 1_800_000_000).is_empty());
        assert!(view.query_whole("ni'hao").is_empty());

        // 旧代视图即使在撤回前已经发布出去,也必须立即失效:
        // 不能因为调用方还持有旧 `Arc` 就继续看到旧代。
        assert!(held_view.withdrawn());
        assert!(!held_view.new_memory_enabled());
        assert!(held_view.query_words("ni", 1_800_000_000, 42.0).is_empty());
        assert!(held_view.query_raw("ni", 1_800_000_000).is_empty());
        assert!(held_view.query_next("你", 1_800_000_000).is_empty());
        assert!(held_view.query_whole("ni'hao").is_empty());

        // 旧代次的安装不得复活已撤回的代。
        engine.set_memory_snapshots_at_generation(
            Some(global_index()),
            None,
            MemoryRevision(10),
            0,
        );
        assert_eq!(engine.memory_visible_generation(), 3);
        assert!(
            engine
                .memory_view()
                .query_words("ni", 1_800_000_000, 42.0)
                .is_empty()
        );

        // 新代次安装才会解除撤回。
        engine.set_memory_snapshots_at_generation(
            Some(global_index()),
            None,
            MemoryRevision(11),
            4,
        );
        assert_eq!(engine.memory_visible_generation(), 4);
        assert!(!engine.memory_view().withdrawn());
        assert!(
            !engine
                .memory_view()
                .query_words("ni", 1_800_000_000, 42.0)
                .is_empty()
        );
    }

    #[test]
    fn a_stale_generation_install_never_replaces_the_current_projection() {
        let mut engine = engine();
        engine.set_memory_snapshots_at_generation(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(31),
            5,
        );
        engine.set_expose_new_memory(true);
        assert!(
            !engine
                .memory_view()
                .query_words("ni", 1_800_000_000, 42.0)
                .is_empty()
        );

        // 旧代安装必须整份忽略:快照、修订号、可见代都不能倒退。
        let revision = engine.set_memory_snapshots_at_generation(None, None, MemoryRevision(99), 4);
        assert_eq!(revision, MemoryRevision(31), "旧代安装不得推进修订号");
        assert_eq!(engine.memory_visible_generation(), 5);
        assert!(
            !engine
                .memory_view()
                .query_words("ni", 1_800_000_000, 42.0)
                .is_empty(),
            "当前代投影绝不能被旧代空快照覆盖"
        );

        // 同代次重建可以替换投影,但不能倒退可见代。
        engine.set_memory_snapshots_at_generation(None, None, MemoryRevision(32), 5);
        assert_eq!(engine.memory_visible_generation(), 5);
        assert!(
            engine
                .memory_view()
                .query_words("ni", 1_800_000_000, 42.0)
                .is_empty()
        );
    }
}
