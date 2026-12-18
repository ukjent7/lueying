//! 引擎的会话状态、配置、上下文与候选选择。
//!
//! `Engine` 的类型和字段留在 crate 根,这里放不涉及按键状态机的 inherent
//! impl;根模块的私有字段对子模块可见,不需要为了拆文件放宽公开 API。

use lueying_ranking::{CandidatePool, PoolRevision};

use crate::input_frame::SealGenerations;

use super::*;

/// 兼容旧名:隐私状态现在有三态,`Unknown` 同样 fail-closed。
pub use lueying_memory::access::PrivacyState as PrivacyMode;
pub use lueying_memory::access::{LearningMode, MemoryAccess, MemoryPolicyInput, PrivacyState};

/// 一次单阶段决策实际落地的两半:摘掉几条、是否重排。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg(any(test, feature = "bench-api"))]
pub struct Applied {
    pub removed: usize,
    pub reordered: bool,
}

/// 宿主补报上下文时的落地时机。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextUpdateMode {
    /// 当前没有候选交互时可以立刻重算;已经翻页/高亮时只影响后续输入。
    RefreshImmediately,
    /// 只更新上下文,下一次按键重算时使用。
    ForNextInput,
    /// 第一次发布前补齐;已经发布过候选就只留给后续输入。
    BeforeFirstPublish,
}

/// 一次上下文更新的落地结果。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextUpdate {
    /// 宿主上下文是否被接受(私密状态或过期版本可能拒绝)。
    pub applied: bool,
    /// 是否立即重算了当前候选。
    pub refreshed: bool,
}

/// 进程内共享的空个人词库。个人数据不可暴露时,所有读取路径都改读这份视图。
///
/// 只读:写入路径仍然只碰 `Engine::user`,这里不会因为任何输入而变化。
/// 共用一份而不是每次新建,是为了让解码器的词库修订号在受限状态内保持稳定。
pub(crate) fn empty_user() -> SharedUser {
    static EMPTY: std::sync::OnceLock<SharedUser> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(RwLock::new(UserDict::new()))))
}

/// 稳定、无随机种子的 64 位折叠;只用于把多项代次折成一个可比较的值。
///
/// 不用于安全判定,也不写入任何日志:同一个状态在同一构建里永远得到同一个数。
struct Fold(u64);

impl Fold {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn u64(&mut self, value: u64) {
        self.0 ^= value;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01B3);
        self.0 ^= self.0 >> 29;
    }

    fn finish(self) -> u64 {
        let mut value = self.0;
        value ^= value >> 30;
        value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value ^= value >> 27;
        value = value.wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }
}

/// 左文只保留末尾 `CONTEXT_KEEP` 字。
fn truncate_left(text: &mut String) {
    let excess = text.chars().count().saturating_sub(CONTEXT_KEEP);
    if excess > 0 {
        let cut = text
            .char_indices()
            .nth(excess)
            .map_or(text.len(), |(at, _)| at);
        text.replace_range(..cut, "");
    }
}

/// 局部提交片段也只保留末尾 `CONTEXT_KEEP` 字;更早的内容宿主已经能读回。
fn truncate_tail(text: &str) -> String {
    let mut out = text.to_string();
    truncate_left(&mut out);
    out
}

/// 把 `order` 落到它点名的槽位上:`sorted(order)[i]` 最终装 `order[i]`。
///
/// 先建逆置换再按环搬移,每个槽位只碰一次;旧实现的 `position` 扫描在
/// 候选多、排列长时是平方级。
#[cfg(any(test, feature = "bench-api"))]
fn apply_permutation(cands: &mut [Candidate], order: &[usize]) {
    let mut slots = order.to_vec();
    slots.sort_unstable();
    let mut local = std::collections::HashMap::with_capacity(slots.len());
    for (at, &slot) in slots.iter().enumerate() {
        local.insert(slot, at);
    }
    let mut dest_of = vec![usize::MAX; slots.len()];
    for (dest, &source) in order.iter().enumerate() {
        if let Some(&from) = local.get(&source) {
            dest_of[from] = dest;
        }
    }
    let mut seen = vec![false; slots.len()];
    let mut cycle = Vec::with_capacity(slots.len());
    for start in 0..slots.len() {
        if seen[start] {
            continue;
        }
        cycle.clear();
        let mut at = start;
        while !seen[at] {
            seen[at] = true;
            cycle.push(at);
            at = dest_of[at];
        }
        // 环上的值依次搬向 dest;倒序相邻交换等价于一次旋转,不需要临时 Candidate。
        for pair in cycle.windows(2).rev() {
            cands.swap(slots[pair[0]], slots[pair[1]]);
        }
    }
}

/// 把稀疏 `order` 与删掉 `removed` 后的紧凑候选表对齐。
///
/// 对表目标固定为「先重排、再按身份删除」:原序搬移只影响 `order` 点名的槽位,
/// 未点名的候选原位不动;删掉的是被点名的候选本身,不是它重排后所在的槽位。
#[cfg(any(test, feature = "bench-api"))]
fn decision_order(count: usize, order: &[usize], removed: &[usize]) -> Vec<usize> {
    let mut slots = order.to_vec();
    slots.sort_unstable();
    let mut source: Vec<usize> = (0..count).collect();
    for (&slot, &original) in slots.iter().zip(order) {
        source[slot] = original;
    }
    let mut compact = Vec::with_capacity(order.len());
    let mut at = 0;
    for &element in &source {
        if removed.binary_search(&element).is_ok() {
            continue;
        }
        let source = element - removed.partition_point(|&index| index < element);
        if source != at {
            compact.push(source);
        }
        at += 1;
    }
    compact
}

impl Engine {
    pub fn new(dict: std::sync::Arc<Dictionary>, cfg: Config) -> Self {
        let expose_new_memory = cfg.expose_new_memory;
        let long_term_rollout = cfg.long_term_rollout;
        Self {
            dict,
            gram: None,
            charts: Default::default(),
            user: Arc::new(RwLock::new(UserDict::new())),
            learning: true,
            cfg,
            mode: Mode::Chinese,
            fullwidth: false,
            comp: None,
            comp_committed: false,
            phrase: None,
            cands: Vec::new(),
            hidden: Vec::new(),
            hidden_reasons: Vec::new(),
            frame: None,
            rank_frame: None,
            commit_summary: None,
            hl: 0,
            page: 0,
            dq_open: false,
            sq_open: false,
            after_digit: false,
            context: String::new(),
            surrounding: lueying_ranking::SurroundingContext::default(),
            committed_prefix: String::new(),
            anchor_revision: 0,
            right_context_used: false,
            privacy: PrivacyState::Normal,
            access: MemoryAccess::normal(),
            memory_snapshots: memory_view::MemorySnapshotSlot::default(),
            expose_new_memory,
            long_term_rollout,
            context_handled: 0,
            quick_handled: 0,
            last_word: None,
            last_commit: None,
            last_pick: None,
            commit_mode: commit_intent::CommitExecutionMode::Immediate,
            commits: lueying_memory::transaction::CommitLedger::new(),
            continuity: lueying_memory::provenance::ContinuityChain::new(0),
            provenance: lueying_memory::provenance::ProvenanceLedger::new(),
            last_applied_commit: None,
            latest_commit_id: None,
            commit_scope: lueying_memory::provenance::CommitScope::default(),
            revoked_commits: Vec::new(),
            commit_handled: 0,
            pending_commits: Vec::new(),
            unbound_output_commits: Vec::new(),
            identity: lueying_memory::event::IdentitySource::new(),
            composition_id: None,
            composition_ordinal: 0,
            host: String::new(),
            transition_handled: 0,
            now: None,
            rev: 0,
            trace: None,
            word_mask: None,
            modules: Arc::new(module::Modules::new()),
            scheme: Arc::new(scheme::FullPinyin),
            action: None,
            typing: Default::default(),
        }
    }

    /// 挂上宿主组合好的功能模块(链式构造)。
    pub fn with_modules(mut self, modules: Arc<module::Modules>) -> Self {
        self.modules = modules;
        self
    }

    /// 挂上输入方案(链式构造)。默认全拼。
    pub fn with_scheme(mut self, scheme: Arc<dyn scheme::Scheme>) -> Self {
        self.charts.invalidate();
        self.scheme = scheme;
        self
    }

    /// 运行中切换方案。组合尚未落定时直接清掉,避免旧击键按新规则误读。
    pub fn set_scheme(&mut self, scheme: Arc<dyn scheme::Scheme>) {
        if self.scheme.manifest().id == scheme.manifest().id {
            return;
        }
        self.charts.invalidate();
        self.scheme = scheme;
        self.last_pick = None;
        if self.comp.is_some() {
            self.clear_comp();
        }
    }

    /// 挂上语言模型(链式构造;Server 启动时按文件是否存在决定)。
    pub fn with_gram(mut self, gram: std::sync::Arc<Gram>) -> Self {
        self.charts.invalidate();
        self.gram = Some(gram);
        self
    }

    /// 与其他会话共用用户词库(链式构造;Server 里所有宿主共用一份)。
    pub fn with_user(mut self, user: SharedUser) -> Self {
        self.charts.invalidate();
        self.user = user;
        self
    }

    /// 宿主注入当前本地时间;日期/时间/星期候选按它生成,不依赖时区库。
    pub fn set_now(&mut self, now: CivilTime) {
        self.now = Some(now);
    }

    /// 私密字段里关掉用户词库/自动造词学习。切回普通字段时恢复。
    ///
    /// `Unknown` / `Private` 下即使调用方传 `true` 也不能重新打开写入;
    /// 必须先切回普通范围,再按用户/应用配置恢复。
    pub fn set_learning(&mut self, enabled: bool) {
        self.assign_learning(enabled && !self.privacy.is_restricted());
        self.refresh_access(self.privacy);
    }

    /// 当前私密状态。私密状态下不得采集、保留或查询任何正文。
    pub fn privacy_mode(&self) -> PrivacyState {
        self.privacy
    }

    /// 当前统一求值后的有效权限。采集/暴露/持久化路径应读取这里。
    pub fn memory_access(&self) -> MemoryAccess {
        self.access
    }

    /// 个人数据能否被读取。解码、置顶、模块与联想都必须先经过它。
    pub(crate) fn can_expose_personal(&self) -> bool {
        self.access.can_expose
    }

    /// 本次重算使用的个人数据只读视图。
    ///
    /// `can_expose` 为真时就是共享用户词库(普通模式行为不变);私密、未知或
    /// 显式关闭暴露时返回进程内共享的空词库,解码、置顶、原串记忆、近期选择、
    /// 模糊组习惯与所有扩展模块因此都是零个人命中、零置顶、零个人加分。
    ///
    /// 返回共享句柄而不是 `&UserDict`:调用方紧接着还要独占 `charts` 重算,
    /// 借用 `&self` 会把两段生命周期绑在一起。
    pub(crate) fn effective_user_for_read(&self) -> SharedUser {
        if self.can_expose_personal() {
            Arc::clone(&self.user)
        } else {
            empty_user()
        }
    }

    /// 当前隐私状态;与 [`Self::privacy_mode`] 同义,便于按新命名读取。
    pub fn privacy_state(&self) -> PrivacyState {
        self.privacy
    }

    /// 有效用户词库的版本号,供发布前帧识别「个人记忆已变」。
    ///
    /// 私密/未知范围下读到的是空词库(版本 0),与解码看到的个人命中一致。
    pub(crate) fn memory_revision(&self) -> MemoryRevision {
        let shared = self.effective_user_for_read();
        let user = shared
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        MemoryRevision(user.revision())
    }

    /// 发布策略的显式快照。
    ///
    /// 只读真实字段,不含指针、`Arc` 地址或临时哈希。终检把它与令牌里的
    /// 快照逐字段比较,任何一项变化都让旧草案失效。
    pub(crate) fn policy_snapshot(&self) -> crate::input_frame::SealPolicy {
        crate::input_frame::SealPolicy {
            page_size: self.cfg.page_size as u64,
            chinese_punct: self.cfg.chinese_punct,
            learning: self.learning,
            expose_new_memory: self.expose_new_memory,
            long_term_word: self.cfg.long_term_rollout.word_level,
            long_term_transitions: self.cfg.long_term_rollout.transitions,
            long_term_constructed: self.cfg.long_term_rollout.constructed_phrases,
            long_term_domain: self.cfg.long_term_rollout.domain_auto_promotion,
            word_mask: self.word_mask.is_some(),
            action: self.action.is_some(),
            modules: self.modules.manifests().count() as u64,
            scheme_id: self.scheme.manifest().id,
        }
    }

    /// 策略单调代:引擎候选版本只增不减,策略快照变化时由请求入口先推进。
    ///
    /// 策略维同时比较这个单调代与 [`Self::policy_snapshot`];后者负责兜住
    /// 页大小、暴露开关这类不推进候选版本的设置。
    pub(crate) fn policy_generation(&self) -> u64 {
        let snapshot = self.policy_snapshot();
        self.frame
            .as_ref()
            .map_or(self.rev, |frame| frame.policy_generation(&snapshot))
    }

    /// 记忆代次:个人词库版本与新索引修订的折叠值。
    ///
    /// 隐私/未知范围下读到的是空词库(版本 0),与解码看到的零个人命中一致。
    pub(crate) fn memory_generation(&self) -> u64 {
        let shared = self.effective_user_for_read();
        let user = shared
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fold = Fold::new(0xCBF2_9CE4_8422_2325);
        fold.u64(user.revision());
        fold.u64(self.memory_view().memory_revision().0);
        fold.u64(u64::from(self.access.can_expose));
        fold.finish()
    }

    /// 引擎侧的七项代次快照(会话身份留 0,由管道层补上)。
    ///
    /// 锁外草案构建与锁内终检都从这一个函数取值,不存在第二套口径。
    pub fn seal_generations(&self) -> SealGenerations {
        SealGenerations {
            session_id: 0,
            incarnation: 0,
            instance: 0,
            input_gen: self.rev,
            seq: 0,
            anchor_gen: self.anchor_revision,
            context_gen: SealGenerations::context_generation(0, self.surrounding.epoch),
            context_sequence: 0,
            context_epoch: self.surrounding.epoch,
            visible_gen: 0,
            privacy_gen: self.access.privacy_generation,
            memory_gen: self.memory_generation(),
            memory_revision: self.memory_revision().0,
            memory_index_revision: self.memory_view().memory_revision().0,
            policy_gen: self.policy_generation(),
            policy: self.policy_snapshot(),
        }
    }

    /// 加上管道会话身份与上下文采集序号的七项代次快照。
    ///
    /// 会话号/实例号来自连接层,上下文采集序号与焦点代次一起折叠成上下文
    /// 代次;其余六项全部由引擎自己的状态决定。
    pub fn seal_generations_for(
        &self,
        session_id: u64,
        incarnation: u64,
        context_sequence: u64,
        context_epoch: u64,
    ) -> SealGenerations {
        SealGenerations {
            session_id,
            incarnation,
            context_gen: SealGenerations::context_generation(context_sequence, context_epoch),
            context_sequence,
            context_epoch,
            ..self.seal_generations()
        }
    }

    /// 带实例号、请求序号与可见代的七项代次快照。
    ///
    /// `instance`/`seq`/`visible_gen` 由调用方(批 C)传入;核心只逐值比较,
    /// 不再从指针或局部哈希反推身份。
    #[allow(clippy::too_many_arguments)]
    pub fn seal_generations_with_page(
        &self,
        session_id: u64,
        incarnation: u64,
        instance: u64,
        seq: u64,
        visible_gen: u64,
        context_sequence: u64,
        context_epoch: u64,
    ) -> SealGenerations {
        SealGenerations {
            session_id,
            incarnation,
            instance,
            seq,
            visible_gen,
            context_gen: SealGenerations::context_generation(context_sequence, context_epoch),
            context_sequence,
            context_epoch,
            ..self.seal_generations()
        }
    }

    /// 最近一次发布帧的输入代次;封口后自检用。
    pub fn rank_frame_engine_revision(&self) -> Option<u64> {
        self.rank_frame.as_ref().map(|frame| frame.engine_revision)
    }

    /// 最近上屏且仍然紧邻当前左文的词。
    ///
    /// 宿主原文可能已经把本组合的局部提交算进去;词级转移与模型上下文
    /// (会话快照、发布前帧)都必须看到同一个结论。
    pub(crate) fn adjacent_word(&self) -> Option<String> {
        self.last_word
            .as_deref()
            .filter(|word| !word.is_empty() && self.context.ends_with(word))
            .or_else(|| {
                self.last_commit
                    .as_ref()
                    .filter(|anchor| anchor.matches_tail(&self.context))
                    .map(|anchor| anchor.word())
            })
            .map(str::to_owned)
    }

    /// 显式切换私密状态。私密/未知时立即丢弃双侧正文与局部提交锚点;
    /// 恢复普通状态只解除限制,是否学习仍由 [`Self::set_learning`] 决定。
    pub fn set_privacy_mode(&mut self, mode: PrivacyState) {
        if self.privacy == mode {
            return;
        }
        let previous = self.privacy;
        self.apply_privacy_mode(mode);
        self.refresh_access(previous);
    }

    /// 兼容旧布尔接口:`true` 等同 `Private`,`false` 等同 `Normal`。
    pub fn set_private(&mut self, private: bool) {
        self.set_privacy_mode(if private {
            PrivacyState::Private
        } else {
            PrivacyState::Normal
        });
    }

    /// 按统一策略计算并落地有效权限。
    ///
    /// 应用级禁学只能收紧用户配置;普通 Context 回报通过这里重算时,
    /// 不会把禁学覆盖回可学习状态。隐私状态切到 `Private` / `Unknown`
    /// 会清空双侧宿主上下文并递增 `privacy_generation`。
    pub fn apply_memory_policy(&mut self, input: &MemoryPolicyInput) -> MemoryAccess {
        let previous = self.privacy;
        let input = MemoryPolicyInput {
            last_privacy: previous,
            privacy_generation: self.access.privacy_generation,
            ..*input
        };
        let access = MemoryAccess::evaluate(&input);
        if self.privacy != access.privacy {
            self.apply_privacy_mode(access.privacy);
        }
        self.assign_learning(access.learning != LearningMode::Disabled);
        self.adopt_access(access);
        access
    }

    /// 落地一次权限求值的结果。
    ///
    /// 个人数据可见性一变,前缀图与词命中缓存必须整体作废:否则私密输入会
    /// 复用普通输入的命中/置顶,切回普通范围时又会把空视图的缓存带回来。
    /// 已经起了组合就当场重算,不让旧候选留在屏幕上。
    fn adopt_access(&mut self, access: MemoryAccess) {
        let exposure_changed = self.access.can_expose != access.can_expose;
        let generation_changed = self.access.privacy_generation != access.privacy_generation;
        self.access = access;
        if generation_changed {
            // 隐私代次推进:断链,并丢弃旧代次的待确认提交(共享用户词库不等待 ACK)。
            self.continuity.observe_privacy(access.privacy_generation);
            self.revoke_commits_for_privacy(access.privacy_generation);
        }
        if exposure_changed {
            self.charts.invalidate();
            if self.comp.is_some() {
                self.refresh_candidates();
            }
        }
    }

    /// 只改学习开关;隐私状态由 [`Self::apply_privacy_mode`] 决定。
    fn assign_learning(&mut self, enabled: bool) {
        if self.learning == enabled {
            return;
        }
        self.learning = enabled;
        // 关闭学习只影响词库/记忆写入;是否禁止采集正文由
        // `apply_privacy_mode` 单独决定。两者都切换时才丢弃前一段文本。
        self.update_host_context(None);
        self.phrase = None;
        if self.comp.is_some() {
            self.refresh_candidates();
        }
    }

    /// 落地隐私状态并清空与旧状态绑定的正文/锚点。
    fn apply_privacy_mode(&mut self, mode: PrivacyState) {
        if self.privacy == mode {
            return;
        }
        self.privacy = mode;
        match mode {
            PrivacyState::Private | PrivacyState::Unknown => {
                self.learning = false;
                self.committed_prefix.clear();
                self.surrounding.clear_for_private();
                self.context.clear();
                self.break_word_context();
                // 隐私切换必须断链:不能用隐私前/后的片段互相佐证,也绝不
                // 因为跨过隐私边界而生成负反馈。
                self.break_continuity(lueying_memory::provenance::ChainBreak::PrivacyChanged);
                // 待确认的分段造词与误选判定也属于上一个输入范围的个人历史。
                self.phrase = None;
                self.last_pick = None;
                self.right_context_used = false;
                self.bump_anchor();
            }
            PrivacyState::Normal => {
                self.surrounding.private = false;
            }
        }
        self.invalidate_attested_context(false);
    }

    /// 重新求值引擎自身的权限;`previous` 用于判断隐私代次是否需要递增。
    fn refresh_access(&mut self, previous: PrivacyState) {
        let input = MemoryPolicyInput {
            user_learning: if self.learning {
                LearningMode::Persistent
            } else {
                LearningMode::Disabled
            },
            app_learning: None,
            privacy: self.privacy,
            last_privacy: previous,
            focused: true,
            scope_authorized: true,
            host_read_enabled: true,
            capture_enabled: true,
            expose_enabled: true,
            neural_memory_enabled: true,
            evaluation_enabled: true,
            privacy_generation: self.access.privacy_generation,
        };
        let access = MemoryAccess::evaluate(&input);
        self.adopt_access(access);
    }

    /// 记录宿主 exe 名,供功能模块读取;空名表示未知宿主。
    pub fn set_host(&mut self, host: &str) {
        let next = host.trim().to_ascii_lowercase();
        if self.host == next {
            return;
        }
        self.host = next;
        // 应用作用域变化:旧片段的归属链不能延伸到新宿主。
        if !self.continuity.is_empty() {
            self.break_continuity(lueying_memory::provenance::ChainBreak::ScopeChanged);
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        // 数字状态跟着文档走,不随中/英切换重置:英文态直通 `3` 后切回中文,
        // 紧接着的 `.` 仍应按小数点处理。
        if mode == Mode::English {
            self.clear_comp();
        }
    }

    pub fn fullwidth(&self) -> bool {
        self.fullwidth
    }

    /// 全角只改后续按键的输出,不落定或改写已经敲了一半的拼音。
    pub fn set_fullwidth(&mut self, fullwidth: bool) {
        self.fullwidth = fullwidth;
    }

    pub fn composition(&self) -> Option<&Composition> {
        self.comp.as_ref()
    }

    /// 基准专用:丢掉前缀图后按整串冷重算,和逐键输入的末次结果走同一入口。
    /// 产品构建不编译这个方法。
    #[cfg(feature = "bench-api")]
    #[doc(hidden)]
    pub fn bench_cold_recompute(&mut self, raw: &str) {
        self.charts.invalidate();
        self.comp = Some(Composition {
            raw: raw.into(),
            cursor: raw.len(),
            seg_spans: Vec::new(),
        });
        self.recompute();
    }

    pub fn candidates(&self) -> Vec<String> {
        self.cands.iter().map(|c| c.text.clone()).collect()
    }

    /// 带来源标记的候选。重排只应把 `full` 候选移到首位;`trusted` 是
    /// 是否由词典精确回答整个按键,`edits` 是模糊改动处数。
    pub fn candidates_detailed(&self) -> &[Candidate] {
        &self.cands
    }

    /// 开启候选生命周期追踪。只对随后重算的组合生效;关闭时没有开销。
    pub fn enable_trace(&mut self) {
        self.trace = Some(crate::trace::Tracer::default());
    }

    /// 关闭追踪并丢弃报告。
    pub fn disable_trace(&mut self) {
        self.trace = None;
    }

    /// 当前输入的证据视图;还没有组合时为 `None`。
    ///
    /// 音节图与规范边界只建一次,英文判断、解码与纠错共用。候选池建立后的
    /// 词典/英文命中信号在每次发布前补齐,供语言仲裁与诊断共用。
    pub fn input_frame(&self) -> Option<&input_frame::InputFrame> {
        self.frame.as_ref()
    }

    /// 当前候选的 `lueying-ranking` 视图。
    ///
    /// Phase 2 起生产发布直接消费这个池:已发布候选在前,发布器隐藏的组合
    /// 整句在后。池版本与 [`Self::revision`] 同步,跨版本引用必须重新解析。
    pub fn candidate_pool(&self) -> CandidatePool {
        match self.frame.as_ref() {
            Some(frame) => {
                let mut view = frame.view();
                view.revision = PoolRevision(self.rev);
                crate::publication::pool_of(&self.cands, &self.hidden, &view)
            }
            None => CandidatePool::new(PoolRevision(self.rev)),
        }
    }

    /// 唯一发布器隐藏的候选(组合整句预算、家族预算等)。不进入普通翻页,
    /// 留给将来的「更多整句」入口与诊断。
    pub fn hidden_candidates(&self) -> &[Candidate] {
        &self.hidden
    }

    /// 与 [`Self::hidden_candidates`] 逐条对齐的隐藏理由。
    pub fn hidden_reasons(&self) -> &[trace::LossReason] {
        &self.hidden_reasons
    }

    /// 当前发布版本号。发布名单每次变化都推进。
    pub fn publication_revision(&self) -> u64 {
        self.rev
    }

    /// 当前追踪报告;未开启时为 `None`。
    pub fn trace_report(&self) -> Option<&crate::trace::TraceReport> {
        self.trace.as_ref().map(crate::trace::Tracer::report)
    }

    /// 目标文字在最近一次追踪里的归因结果。
    pub fn trace_explain(&self, text: &str) -> Option<crate::trace::TargetTrace> {
        self.trace
            .as_ref()
            .map(|trace| trace.report().explain(text))
    }

    /// 设置诊断用的整词屏蔽视图。只影响随后的解码,不修改词典与用户词库。
    pub fn set_word_mask<I, S>(&mut self, words: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.word_mask = Some(Arc::new(mask::WordMask::new(words)));
        self.charts.invalidate();
        if self.comp.is_some() {
            self.refresh_candidates();
        }
    }

    /// 清掉整词屏蔽视图。
    pub fn clear_word_mask(&mut self) {
        if self.word_mask.take().is_none() {
            return;
        }
        self.charts.invalidate();
        if self.comp.is_some() {
            self.refresh_candidates();
        }
    }

    fn refresh_candidates(&mut self) {
        self.recompute();
    }

    /// 排序、剪枝或提升之后的再次发布。与 `recompute` 共用唯一发布器;
    /// 已经隐藏的组合整句不会因为模型重排重新进入普通翻页列表。
    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn republish(&mut self) {
        if self.cands.is_empty() {
            return;
        }
        let Some(frame) = self.frame.as_ref() else {
            return;
        };
        let mut view = frame.view();
        view.revision = PoolRevision(self.rev);
        let cands = std::mem::take(&mut self.cands);
        let pool = candidate_pool::adapt_pool(&cands, &view);
        let policy = crate::publication::publish_policy(&self.context, frame, &pool);
        let published =
            crate::publication::publish_legacy(&cands, &pool, &policy, self.cfg.page_size);
        for (candidate, reason) in published.hidden.iter().zip(&published.hidden_reasons) {
            if !self.hidden.iter().any(|known| known.text == candidate.text) {
                self.hidden.push(candidate.clone());
                self.hidden_reasons.push(*reason);
            }
        }
        self.cands = published.candidates;
    }

    /// 候选集合版本号。异步结果只在版本号未变时落地。
    pub fn revision(&self) -> u64 {
        self.rev
    }

    /// 候选集合发生变化:统一在这里推版本号,调用方只表达「变了」。
    pub(crate) fn bump_revision(&mut self) {
        self.rev = self.rev.wrapping_add(1);
        // 输入证据的版本必须跟候选集合同步,候选池引用才能按版本校验。
        if let Some(frame) = self.frame.as_mut() {
            frame.revision = PoolRevision(self.rev);
        }
    }

    /// 当前组合里是否已经上屏过分段词。
    pub fn composition_committed(&self) -> bool {
        self.comp_committed
    }

    /// 上屏后立即取下一词建议。没有组合也能调用：读取最近上屏的词与用户词序，
    /// 返回最多 `limit` 条不同词。首位按用户实际接过的强度排序，再优先覆盖
    /// 不同首字，避免 N 条建议全是同一个开头。
    pub fn predict_next(&self, limit: usize) -> Vec<NextWord> {
        let Some(previous) = self.last_word.as_deref() else {
            return Vec::new();
        };
        self.predict_after(previous, limit)
    }

    /// 指定前词的下一词建议。宿主在组合结束后拿着刚落定的词调用，模拟与
    /// 测试也用它逐词评估；与 [`Self::predict_next`] 共用同一份用户词序。
    /// 先每个首字取一条最强的，再补齐其余词，避免 N 条建议挤在同一个开头。
    pub fn predict_after(&self, previous: &str, limit: usize) -> Vec<NextWord> {
        // 个人词序也是个人数据:私密、未知或显式关闭暴露时一律不读,
        // 联想命中为 0,词序本身仍原样留在本机。
        if limit == 0 || previous.is_empty() || !self.can_expose_personal() {
            return Vec::new();
        }
        let user_shared = self.effective_user_for_read();
        let user = user_shared.read().unwrap_or_else(|p| p.into_inner());
        let words = user.predict_next(Some(previous), limit.saturating_mul(4).max(limit));
        let mut out: Vec<NextWord> = Vec::with_capacity(limit);
        let mut firsts = std::collections::HashSet::new();
        for diverse in [true, false] {
            for word in &words {
                if out.len() >= limit {
                    break;
                }
                let first = word.chars().next().unwrap_or('\0');
                if diverse && !firsts.insert(first) {
                    continue;
                }
                if out.iter().any(|known| known.text == *word) {
                    continue;
                }
                out.push(NextWord {
                    text: word.clone(),
                    key: user.key_for_word(word).map(str::to_string),
                });
            }
        }
        out.truncate(limit);
        out
    }

    /// 有效左文,最多 [`crate::CONTEXT_KEEP`] 字。只含左侧,右文另见
    /// [`Self::right_context`]。
    pub fn context(&self) -> &str {
        &self.context
    }

    /// 宿主与局部提交合并后的双侧上下文。
    pub fn surrounding_context(&self) -> &lueying_ranking::SurroundingContext {
        &self.surrounding
    }

    /// 本帧的编辑意图(规格 5.8)。
    ///
    /// 宿主报回的意图优先:选区替换与非空右文的插入语义只能由宿主事实确定。
    /// 只有宿主仍报「普通续写」而本会话确实有尚未被宿主读回的局部已提交片段时,
    /// 才补上 [`lueying_ranking::EditIntent::LocalCompletion`]。这是纯读推导,
    /// 不改写宿主上下文,也不会引起锚点反复递增。
    pub fn edit_intent(&self) -> lueying_ranking::EditIntent {
        match self.surrounding.edit_intent {
            lueying_ranking::EditIntent::Continuation
                if !self.committed_prefix.is_empty() && !self.privacy.is_restricted() =>
            {
                lueying_ranking::EditIntent::LocalCompletion
            }
            intent => intent,
        }
    }

    /// 右侧正文;`None` 表示未知,`Some("")` 表示确认右侧为空。
    pub fn right_context(&self) -> Option<&str> {
        self.surrounding.right_text()
    }

    /// 右侧正文是否实际参与过最近一次重算。
    pub fn right_context_used(&self) -> bool {
        self.right_context_used
    }

    /// 上下文锚点版本;宿主文本、焦点或局部提交变化时递增。
    pub fn anchor_revision(&self) -> u64 {
        self.anchor_revision
    }

    /// 整体替换双侧上下文并立即刷新当前候选。
    pub fn set_surrounding_context(&mut self, context: lueying_ranking::SurroundingContext) {
        // 显式设置是权威替换:旧组合的局部提交片段不再续接到新左文后。
        self.committed_prefix.clear();
        let update =
            self.update_surrounding_context(context, ContextUpdateMode::RefreshImmediately);
        // 宿主左文可能与上一轮完全相同,但局部片段刚被清掉;有效左文仍需重算。
        self.rebuild_effective_context();
        if !update.refreshed && self.comp.is_some() && self.page == 0 && self.hl == 0 {
            self.refresh_candidates();
        }
    }

    /// 更新双侧上下文。宿主补报不得让已经展示的候选突然跳动,所以翻页或
    /// 高亮之后只保存新上下文,留到下一次按键重算。
    ///
    /// 编辑意图(`ReplaceSelection` / `Insert` / `Continuation`)原样保留在
    /// [`lueying_ranking::SurroundingContext`] 里;它变化时和左右文变化一样
    /// 属于锚点变化,需要重算薄薄一层候选排序。
    pub fn update_surrounding_context(
        &mut self,
        mut context: lueying_ranking::SurroundingContext,
        mode: ContextUpdateMode,
    ) -> ContextUpdate {
        if self.privacy.is_restricted() && !context.private {
            return ContextUpdate::default();
        }
        // 局部已上屏片段已经包含在宿主读回里:以锚点内容消除重复,并停止
        // 继续追加;宿主读数从此成为该片段的权威来源。
        if context.left.text().is_some_and(|left| {
            !self.committed_prefix.is_empty() && left.ends_with(&self.committed_prefix)
        }) {
            self.committed_prefix.clear();
        }
        if context.private {
            context.clear_for_private();
            self.set_privacy_mode(PrivacyState::Private);
        }
        let epoch_changed = context.epoch != self.surrounding.epoch;
        let anchor_changed = context.left != self.surrounding.left
            || context.right != self.surrounding.right
            || context.edit_intent != self.surrounding.edit_intent
            || epoch_changed;
        // 宿主报回的左文仍以本 IME 最后一次提交结尾时链继续;否则说明发生了
        // 外部编辑/粘贴/跳转或宿主改写,断链且不生成任何长期负反馈。
        if let Some(left) = context.left.text() {
            self.continuity.verify_tail(left);
        }
        self.surrounding = context;
        if epoch_changed {
            self.committed_prefix.clear();
        }
        if anchor_changed {
            self.bump_anchor();
            self.rebuild_effective_context();
        }
        let interactive = self.page != 0 || self.hl != 0;
        let refresh = self.comp.is_some()
            && match mode {
                ContextUpdateMode::RefreshImmediately => !interactive,
                ContextUpdateMode::BeforeFirstPublish => self.cands.is_empty() && !interactive,
                ContextUpdateMode::ForNextInput => false,
            };
        if refresh {
            self.refresh_candidates();
        } else if anchor_changed {
            self.invalidate_attested_context(false);
        }
        ContextUpdate {
            applied: true,
            refreshed: refresh,
        }
    }

    /// 用光标前文本替换上下文,只保留末尾 [`crate::CONTEXT_KEEP`] 字。
    ///
    /// TSF 在组合开始时上报左邻文本;它包含之前所有已上屏内容,因此可以整体替换。
    /// 旧接口没有右文能力:右文保持未知。
    pub fn set_context(&mut self, text: &str) {
        self.set_surrounding_context(lueying_ranking::SurroundingContext::left_only(text));
    }

    /// 宿主补报的左邻文本供下次重算使用。当前候选顺序与选词保持一致。
    /// 私密输入用 `None` 清空上下文与学习锚点。
    pub fn update_host_context(&mut self, text: Option<&str>) {
        if let Some(text) = text {
            let context = lueying_ranking::SurroundingContext::left_only(text);
            let _ = self.update_surrounding_context(context, ContextUpdateMode::ForNextInput);
        } else {
            self.reset_context();
            self.invalidate_attested_context(false);
        }
    }

    fn bump_anchor(&mut self) {
        self.anchor_revision = self.anchor_revision.wrapping_add(1);
    }

    /// 把宿主左文与局部已上屏片段合成有效左文。
    fn rebuild_effective_context(&mut self) {
        if self.privacy.is_restricted() {
            self.context.clear();
            self.break_word_context();
            self.right_context_used = false;
            return;
        }
        let mut left = self.surrounding.left_text().to_string();
        if !self.committed_prefix.is_empty() && !left.ends_with(&self.committed_prefix) {
            left.push_str(&self.committed_prefix);
        }
        self.context = left;
        truncate_left(&mut self.context);
        self.committed_prefix = truncate_tail(&self.committed_prefix);
        let (dq_open, sq_open) = quote_state(&self.context);
        self.dq_open = dq_open;
        self.sq_open = sq_open;
        let left = self.context.clone();
        self.retain_last_words(&left);
        self.after_digit = ends_with_digit(&left);
        if self
            .last_commit
            .as_ref()
            .is_some_and(|anchor| !anchor.matches_tail(&left))
        {
            self.last_commit = None;
        }
    }

    /// 左邻文本整体替换后,只保留仍在文本末尾的上一个/上上个词。
    pub(crate) fn retain_last_words(&mut self, text: &str) {
        if self
            .last_word
            .as_deref()
            .is_some_and(|word| !text.ends_with(word))
        {
            self.last_word = None;
        }
    }

    /// 清空已上屏上下文(焦点切到别处时调用)。
    pub fn clear_context(&mut self) {
        self.reset_context();
        self.invalidate_attested_context(true);
    }

    fn reset_context(&mut self) {
        self.committed_prefix.clear();
        self.surrounding = lueying_ranking::SurroundingContext::default();
        self.surrounding.private = self.privacy.is_restricted();
        if self.privacy.is_restricted() {
            self.surrounding.clear_for_private();
        }
        self.context.clear();
        self.break_word_context();
        self.last_pick = None;
        self.after_digit = false;
        // 新输入框的引号从开引号重新配对;沿用上一个文档的奇偶会把
        // 句首引号打成闭引号。
        self.dq_open = false;
        self.sq_open = false;
        self.bump_anchor();
        self.right_context_used = false;
    }

    pub(crate) fn break_word_context(&mut self) {
        self.last_word = None;
        self.last_commit = None;
    }

    fn invalidate_attested_context(&mut self, refresh_candidates: bool) {
        if !self.cands.iter().any(|cand| cand.attested_context) {
            return;
        }
        if refresh_candidates && self.comp.is_some() && self.page == 0 && self.hl == 0 {
            self.refresh_candidates();
        } else {
            // 保持已显示的顺序,只撤销对旧上下文的保护。
            for cand in &mut self.cands {
                cand.attested_context = false;
            }
            self.rev = self.rev.wrapping_add(1);
        }
    }

    /// 分段上屏后把文字追加到有效左文。宿主读回若已经包含这段文字,
    /// 由 [`Self::update_surrounding_context`] 的锚点去重,不会重复。
    pub(crate) fn push_context(&mut self, text: &str) {
        if self.privacy.is_restricted() {
            return;
        }
        self.context.push_str(text);
        self.committed_prefix.push_str(text);
        truncate_left(&mut self.context);
        self.committed_prefix = truncate_tail(&self.committed_prefix);
        self.bump_anchor();
    }

    /// 把第 `index` 条候选移到首位并同步内联显示。
    ///
    /// 只换顺序,不增删候选;只有覆盖整个按键且没被用户跳过过的候选可以提升,
    /// 否则模型重排会把刚学到的负分立即抵消。成功返回 `true`。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn promote(&mut self, index: usize) -> bool {
        if index == 0 || index >= self.cands.len() {
            return false;
        }
        if self.cands[0].attested_context
            || !self.cands[index].full
            || self.cands[index].rejected
            || self.cands[index].quick
            || self.cands[index].no_learn
            || self.cands[index].weaker_reading
            || self.cands[index].needs_clause_prefix
        {
            return false;
        }
        // 停顿重排只移动整串候选,保留分段入口的槽位。
        if self.cands[0].full {
            let mut at = index;
            for earlier in (0..index).rev() {
                if self.cands[earlier].full {
                    self.cands.swap(earlier, at);
                    at = earlier;
                }
            }
        } else {
            let cand = self.cands.remove(index);
            self.cands.insert(0, cand);
        }
        self.hl = 0;
        self.page = 0;
        self.bump_revision();
        self.republish();
        self.sync_spans();
        true
    }

    /// Reorder only the listed slots. Reject stale/invalid permutations before moving anything.
    #[cfg(any(test, feature = "bench-api"))]
    pub fn reorder_candidates(&mut self, order: &[usize]) -> bool {
        if !self.reorderable(order) {
            return false;
        }
        self.reorder_slots(order)
    }

    /// 重排前先校验:形状、页号、受保护候选与重复槽位一次看完。
    #[cfg(any(test, feature = "bench-api"))]
    fn reorderable(&self, order: &[usize]) -> bool {
        if order.len() < 2 || order.is_sorted() || self.page != 0 || self.hl != 0 {
            return false;
        }
        if !order.iter().all(|&index| {
            self.cands.get(index).is_some_and(|c| {
                c.full
                    && !c.rejected
                    && !c.quick
                    && !c.no_learn
                    && !c.pinned
                    && !c.learned_enough()
                    && !c.attested_context
                    && !c.weaker_reading
                    && !c.needs_clause_prefix
            })
        }) {
            return false;
        }
        let mut slots = order.to_vec();
        slots.sort_unstable();
        !slots.windows(2).any(|pair| pair[0] == pair[1])
    }

    /// 已通过 [`Self::reorderable`] 的搬移;这里只做逆置换定位与一次收尾。
    #[cfg(any(test, feature = "bench-api"))]
    fn reorder_slots(&mut self, order: &[usize]) -> bool {
        if order.len() < 2 || order.is_sorted() {
            return false;
        }
        apply_permutation(&mut self.cands, order);
        self.bump_revision();
        self.republish();
        self.sync_spans();
        true
    }

    /// 带诊断追踪的同步重排落地:行为与 [`Self::apply_unified_decision`] 完全一致,
    /// 只在追踪开启时额外记录准入窗口、剪枝与最终顺序。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn apply_unified_decision_traced(
        &mut self,
        decision: &lueying_rerank::UnifiedDecision,
    ) -> bool {
        if self.trace.is_none() {
            return self.apply_unified_decision(
                &decision.order,
                &decision.pruned,
                decision.promote,
            );
        }
        let texts: Vec<String> = self.cands.iter().map(|cand| cand.text.clone()).collect();
        let changed =
            self.apply_unified_decision(&decision.order, &decision.pruned, decision.promote);
        if let Some(trace) = self.trace.as_mut() {
            trace.model_decision(
                &texts,
                &decision.compared,
                &decision.order,
                &decision.pruned,
            );
            trace.published(&self.cands);
        }
        changed
    }

    /// 记录一次没有落地结果的同步重排状态(超时、未加载等),只影响诊断报告。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn note_ranking_status(&mut self, status: crate::trace::ModelStatus) {
        if let Some(trace) = self.trace.as_mut() {
            trace.model_status(status);
        }
    }

    /// Applies the unified zero-settle decision: reorder plus prune plus optional promote.
    ///
    /// The permutation must satisfy the same eligibility predicate as
    /// [`Self::reorder_candidates`]; removals use the same guardrail as
    /// [`Self::remove_candidates`], evaluated at each candidate's new position.
    /// Unlearned compositions stay available in the deep tail.
    /// Returns `true` when anything changed.
    #[cfg(any(test, feature = "bench-api"))]
    pub fn apply_unified_decision(
        &mut self,
        order: &[usize],
        pruned: &[usize],
        promote: Option<usize>,
    ) -> bool {
        if self.page != 0 || self.hl != 0 {
            return false;
        }
        if order.len() >= 2 {
            if !order.iter().all(|&index| {
                self.cands.get(index).is_some_and(|c| {
                    c.full
                        && !c.rejected
                        && !c.quick
                        && !c.no_learn
                        && !c.pinned
                        && !c.learned_enough()
                        && !c.attested_context
                        && !c.weaker_reading
                        && !c.needs_clause_prefix
                })
            }) {
                return false;
            }
            let mut slots = order.to_vec();
            slots.sort_unstable();
            if slots.windows(2).any(|pair| pair[0] == pair[1]) {
                return false;
            }
            let reordered = !order.is_sorted();
            if reordered {
                apply_permutation(&mut self.cands, order);
            }
            // `order` reads "post-reorder slot <- pre-reorder index", so the post-reorder
            // position of an original candidate is its rank inside `order`.
            let mut removals = Vec::with_capacity(pruned.len());
            for &index in pruned {
                let pos = order
                    .iter()
                    .position(|&original| original == index)
                    .map(|rank| slots[rank])
                    .unwrap_or(index);
                if self.prunable(pos) {
                    removals.push(pos);
                }
            }
            removals.sort_unstable();
            removals.dedup();
            if !removals.is_empty() {
                // `remove_positions` also advances the revision once.
                self.remove_positions(&mut removals);
            }
            if !reordered && removals.is_empty() {
                return false;
            }
            if removals.is_empty() {
                self.bump_revision();
            }
            // 模型结果只是重排/剪枝证据:展示预算仍由唯一发布器决定。
            self.republish();
            self.sync_spans();
            return true;
        }
        if let Some(index) = promote {
            return self.promote(index);
        }
        false
    }

    /// 单阶段决策的落地:先摘掉模型判为不可能的候选,再把剩下的按决策顺序排好。
    ///
    /// 目标结果固定为「先重排、再按候选身份摘」:`order` 的位置是重排前的显示位置,
    /// 删除的却是候选本身,不能简单把序号往前收 —— 稀疏 order 只点名部分槽位时,
    /// 收序号会让目标槽位错位。这里先在原表上算出重排后的身份排列,再映射到摘完的
    /// 紧凑表上执行一次等价重排(有稀疏排列属性测试逐条对表)。
    ///
    /// 两件事各改一次版本号;调用方在同一个临界区里先比对快照版本,再调这里。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn apply_decision(&mut self, order: &[usize], pruned: &[usize]) -> Applied {
        let removed = self.validated_pruned(pruned);
        if removed.is_empty() {
            return Applied {
                removed: 0,
                reordered: self.reorder_candidates(order),
            };
        }
        // 先按原序号算出「重排后再按身份摘」的同一结果,再落到摘完的紧凑表上。
        // 稀疏 order(只点了几条)不能被当成整表排列,否则删掉中间项后目标槽位会错位。
        let reorder = self
            .reorderable(order)
            .then(|| decision_order(self.cands.len(), order, &removed));
        let mut slots = removed.clone();
        self.remove_positions(&mut slots);
        let reordered = reorder.is_some_and(|order| self.reorder_slots(&order));
        if !reordered {
            self.republish();
        }
        Applied {
            removed: removed.len(),
            reordered,
        }
    }

    /// Benchmark-only replay of a scorer-supplied candidate permutation.
    /// Unlike production reordering, the exported permutation has already passed the
    /// scorer's own eligibility rules, so this replay only validates vector bounds.
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn reorder_candidates_benchmark(&mut self, order: &[usize]) -> bool {
        if order.len() < 2 || order.is_sorted() {
            return false;
        }
        if order.iter().any(|&index| index >= self.cands.len()) {
            return false;
        }
        let mut slots = order.to_vec();
        slots.sort_unstable();
        if slots.windows(2).any(|pair| pair[0] == pair[1]) {
            return false;
        }
        self.reorder_slots(order)
    }

    /// 单阶段接线的删除半边:按**当前显示位置**移除模型判为不可能的候选。
    ///
    /// 位置必须是**这一版候选**上的位置:调用方把决策落地前读到的版本号
    /// 作为 `expected_rev` 传进来,引擎自己比对 [`Self::revision`] —— 版本对不上
    /// 一条都不删。引擎只校验形状与保护项,看不出集合已经换过,所以这道比对
    /// 必须由 API 自己兜住,不能只写在文档里。
    ///
    /// 只有「普通整串候选」可删,其余逐条留下:
    ///
    ///   * 首位永不删,空格与回车永远有东西可上屏;
    ///   * 前缀词与补全是分段上屏的入口,删了就切不回去;
    ///   * `quick`/`no_learn`(日期、金额、表情、动作)是模块生成的固定项,模型看不见;
    ///   * `trusted` 与 `personal > 0` 分别是词典精确命中与用户学过的词;
    ///   * `pinned`/`attested_context`/`learned_enough` 是用户或上文定下的;
    ///
    /// 纠正候选、次级读法、语气词与刚误选过的候选**不在**保护名单里:它们是
    /// 同一串输入的另一种解释,正是模型该判断「哪条不可能」的对象。
    ///
    /// 输入形状不对(空集、越界、重复、含首位、正在翻页)时一条都不动,返回 0:
    /// 这时整批决策都不可信,按位摘除只会删错人。形状合法但碰上保护项时
    /// **逐条跳过**,不连累同批其它位置 —— 模型最没把握的往往正是快捷项,
    /// 让它一个人拖垮整批,等于在最该剪的地方永远剪不动。
    ///
    /// 返回实际摘除的条数;成功时版本号恰好加一,调用方的「异步结果过期」检查
    /// 才有依据。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn remove_candidates(&mut self, expected_rev: u64, indices: &[usize]) -> usize {
        // 版本对不上说明这批位置属于另一版候选,整批作废。
        if self.rev != expected_rev {
            return 0;
        }
        let mut slots = self.validated_pruned(indices);
        let removed = slots.len();
        if removed > 0 {
            self.remove_positions(&mut slots);
            // 剪枝只撤掉候选本身;剩下的展示顺序仍走唯一发布器,不在别处补分层。
            self.republish();
        }
        removed
    }

    /// 校验剪枝位置;返回真正可摘的位置(升序),不修改候选。
    #[cfg(any(test, feature = "bench-api"))]
    fn validated_pruned(&self, indices: &[usize]) -> Vec<usize> {
        if indices.is_empty() || self.page != 0 || self.hl != 0 {
            return Vec::new();
        }
        let mut slots = indices.to_vec();
        slots.sort_unstable();
        if slots[0] == 0
            || slots.last().is_some_and(|&last| last >= self.cands.len())
            || slots.windows(2).any(|pair| pair[0] == pair[1])
        {
            return Vec::new();
        }
        slots.retain(|&index| self.prunable(index));
        slots
    }

    /// 引擎自己允许剪掉的位置:普通整串候选,且没有任何一方已经为它背书。
    ///
    /// 保护名单就是「有人替它说过话」的那几项:`quick`/`no_learn` 是模块生成的
    /// 固定项,`trusted` 是词典精确命中,`personal > 0` 是用户学过,
    /// `pinned`/`attested_context`/`learned_enough` 是用户或上文定下的。
    ///
    /// 名单**不收**纠正候选(`correction`)、次级读法(`weaker_reading`)、
    /// 语气词(`needs_clause_prefix`)与刚误选过的(`rejected`):它们都是同一串
    /// 输入的另一种解释(「你好好」之于「你好」、「你好」之于「拟好」),
    /// 恰恰是模型该判断「哪条不可能」的对象。重排那边对它们更保守 —— 重排只是
    /// 不动它们的位,删掉是更重的动作,两个口径不一样是有意的。
    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn prunable(&self, index: usize) -> bool {
        let Some(cand) = self.cands.get(index) else {
            return false;
        };
        index != 0
            && cand.full
            && !cand.quick
            && !cand.no_learn
            && !cand.trusted
            && cand.personal <= 0.0
            && !cand.pinned
            && !cand.attested_context
            && !cand.learned_enough()
            && !self.comp.as_ref().is_some_and(|comp| {
                if !self.learning || !self.can_expose_personal() {
                    return false;
                }
                let user_shared = self.effective_user_for_read();
                let user = user_shared.read().unwrap_or_else(|p| p.into_inner());
                user.recent_pick(self.scheme.manifest().id, &comp.raw)
                    .is_some_and(|pick| cand.matches_pick(pick))
            })
    }

    /// 已校验过的位置集合:单趟压实,再把版本号推一格。
    ///
    /// 首位不在集合里,内联切分本该原样有效;仍然重钉一遍,护栏将来放宽时
    /// 这里才是真正的修复点。
    #[cfg(any(test, feature = "bench-api"))]
    fn remove_positions(&mut self, slots: &mut [usize]) {
        slots.sort_unstable();
        let mut at = 0;
        let mut next = 0;
        self.cands.retain(|_| {
            let remove = next < slots.len() && at == slots[next];
            next += usize::from(remove);
            at += 1;
            !remove
        });
        self.hl = 0;
        self.page = 0;
        self.sync_spans();
        self.bump_revision();
    }

    /// Benchmark-only removal of candidates by current display position.
    /// Stage 2 offline replays use this to measure pruning without changing production policy.
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn remove_candidates_benchmark(&mut self, indices: &[usize]) -> bool {
        let mut indices = indices.to_vec();
        indices.sort_unstable();
        if indices.iter().any(|&index| index >= self.cands.len())
            || indices.windows(2).any(|pair| pair[0] == pair[1])
        {
            return false;
        }
        self.remove_positions(&mut indices);
        true
    }

    pub fn highlight(&self) -> usize {
        self.hl
    }

    /// 移动高亮而不提交;宿主自绘候选时由 TSF 的 `SetSelection` 调用。
    /// 页号跟随高亮,内联预览与随后点选的内容保持一致。
    pub fn set_highlight(&mut self, index: usize) -> bool {
        if index >= self.cands.len() || index == self.hl {
            return false;
        }
        self.hl = index;
        self.page = index / self.cfg.page_size.max(1);
        self.sync_spans();
        true
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn page_size(&self) -> usize {
        self.cfg.page_size
    }

    /// 候选窗按内容自适应条数(横排放得下几条放几条);页大小跟随时,
    /// 数字键选中的与眼前看到的始终是同一条,翻页也不会跳过被挤掉的候选。
    /// 高亮不动,页号跟随高亮落到新页大小下的所在页。
    pub fn set_page_size(&mut self, size: usize) {
        let size = size.max(1);
        if self.cfg.page_size == size {
            return;
        }
        self.cfg.page_size = size;
        self.page = self.hl / size;
    }

    /// 上下翻一页;到边界返回 `false`。
    pub fn page_by(&mut self, delta: i32) -> bool {
        let ps = self.cfg.page_size.max(1);
        let pages = self.cands.len().div_ceil(ps);
        if pages <= 1 {
            return false;
        }
        // 用 i64 再夹紧:`page + i32::MAX` 在 i32 上会溢出。
        let next = (self.page as i64 + i64::from(delta)).clamp(0, pages as i64 - 1) as usize;
        if next == self.page {
            return false;
        }
        self.page = next;
        self.hl = next.saturating_mul(ps);
        self.sync_spans();
        true
    }

    /// 上下移动高亮;跨过页边界时页号一起走,候选窗始终有高亮项。
    pub(crate) fn move_highlight(&mut self, delta: i32) {
        if self.cands.is_empty() {
            return;
        }
        let last = self.cands.len() - 1;
        let next = (self.hl as i64 + i64::from(delta)).clamp(0, last as i64) as usize;
        if next == self.hl {
            return;
        }
        self.hl = next;
        self.page = next / self.cfg.page_size.max(1);
        self.sync_spans();
    }

    /// 高亮换候选后音节切分跟着换:隔音符判断与候选窗切分按当前高亮的边界。
    pub(crate) fn sync_spans(&mut self) {
        if let Some(cand) = self.cands.get(self.hl)
            && let Some(comp) = self.comp.as_mut()
        {
            comp.seg_spans = cand.spans.clone();
        }
    }

    /// 当前页第 `slot` 条的全局序号;`slot` 越出页大小时返回 `None`。
    /// 页大小为 1 时 `slot=1` 必须被拒,不能悄悄落到下一页。
    fn page_slot(&self, slot: usize) -> Option<usize> {
        let ps = self.cfg.page_size.max(1);
        (slot < ps).then(|| self.page.saturating_mul(ps).saturating_add(slot))
    }

    /// 候选窗点选当前页第 `slot` 条(0 基);返回上屏事件。
    pub fn pick_in_page(&mut self, slot: usize) -> Vec<Event> {
        match self.page_slot(slot) {
            Some(index) => self.pick(index),
            None => Vec::new(),
        }
    }

    /// 置顶当前页第 `slot` 条:整个组合键下记住该词,此后直接放首位。
    /// 只收覆盖整串的普通候选或完整英文输出;返回是否置顶成功。
    pub fn pin_in_page(&mut self, slot: usize) -> bool {
        self.page_slot(slot).is_some_and(|index| self.pin(index))
    }

    pub fn pin(&mut self, index: usize) -> bool {
        let Some(cand) = self.cands.get(index).cloned() else {
            return false;
        };
        if cand.quick
            || (cand.no_learn && cand.action.is_none())
            || (!cand.full && !cand.verbatim_english)
        {
            return false;
        }
        let Some(comp) = self.comp.as_ref() else {
            return false;
        };
        // 键用方案展开后的规范串,并去掉隔音符:同一串字母的不同切分
        // (xian / xi'an)以及双拼与全拼都落到同一个置顶槽。
        let key = self.scheme.expand(&comp.raw).key.replace('\'', "");
        // 动作候选置顶写 `!命令 id`;重建时据此把它放回首位。
        if let Some(id) = cand.action.as_deref() {
            let pin = format!("!{id}");
            self.user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .pin(&key, &pin);
            self.refresh_candidates();
            if let Some(pos) = self.cands.iter().position(|cand| cand.pinned) {
                self.hl = pos;
                self.page = pos / self.cfg.page_size.max(1);
                self.sync_spans();
            }
            return true;
        }
        let text = cand.learning_text();
        self.user
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .pin(&key, text);
        self.refresh_candidates();
        // 置顶词保持高亮,后续按键接着补全。
        if let Some(pos) = self.cands.iter().position(|cand| cand.pinned) {
            self.hl = pos;
            self.page = pos / self.cfg.page_size.max(1);
            self.sync_spans();
        }
        true
    }

    /// 降权当前页第 `slot` 条:同键减弱一次记忆,让位给相邻候选。
    pub fn demote_in_page(&mut self, slot: usize) -> bool {
        self.page_slot(slot).is_some_and(|index| self.demote(index))
    }

    pub fn demote(&mut self, index: usize) -> bool {
        let Some(cand) = self.cands.get(index).cloned() else {
            return false;
        };
        if cand.quick || cand.no_learn {
            return false;
        }
        let Some(comp) = self.comp.as_ref() else {
            return false;
        };
        let key = cand
            .learn_key
            .clone()
            .unwrap_or_else(|| self.scheme.key_for_spans(&comp.raw, &cand.spans));
        let text = cand.learning_text();
        {
            let mut user = self.user.write().unwrap_or_else(|p| p.into_inner());
            let forgotten = user.forget_pick(self.scheme.manifest().id, &comp.raw, text);
            if cand.verbatim_english {
                user.demote_english(text);
            } else {
                user.skip(&key, text);
                if forgotten {
                    user.mispick_raw(&comp.raw.replace('\'', ""), text);
                }
            }
        }
        self.refresh_candidates();
        true
    }

    /// 宿主要求原样落定内联拼音原文(搜索框按 Enter):不补全剩余拼音,
    /// 也不改选候选。返回上屏文本。
    pub fn finalize_raw(&mut self) -> Option<String> {
        let mut text = self.commit_raw()?;
        // 原样落定没有提交意图:宿主文档末尾不再能用本 IME 片段验证。
        self.break_continuity(lueying_memory::provenance::ChainBreak::HostRewrite);
        if !self.modules.is_empty() {
            let ctx = module::CommitContext {
                host: &self.host,
                mode: self.mode,
            };
            self.modules.commit(&ctx, &mut text);
        }
        self.after_digit = ends_with_digit(&text);
        // 原样落定没有词边界信息,下一条候选不沿用整段显示文本作为前词。
        self.break_word_context();
        Some(text)
    }

    /// 按全局候选序号点选;宿主自绘候选时可能直接给绝对序号。
    pub fn pick(&mut self, index: usize) -> Vec<Event> {
        if index >= self.cands.len() {
            return Vec::new();
        }
        self.commit_handled = 0;
        self.hl = index;
        // 点选动作候选执行命令,不上屏文字。
        let mut events = match self.take_action(index) {
            Some(id) => vec![Event::Action(id)],
            None => self
                .commit_highlighted(true)
                .map(|text| vec![Event::Commit(text)])
                .unwrap_or_default(),
        };
        self.apply_output(self.mode, &mut events);
        self.note_events(&events);
        events
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// 应用设置变更;组合中立刻按新配置重算候选。
    pub fn set_config(&mut self, cfg: Config) {
        self.cfg = cfg;
        if self.comp.is_some() {
            self.refresh_candidates();
        } else {
            self.page = 0;
            self.hl = 0;
        }
    }

    /// 宿主绑定表把当前整串输入映射到一个动作;不匹配时传 `None`。
    /// 动作只在整串完全匹配时作为候选出现,组合在时立即重算。
    pub fn set_action(&mut self, action: Option<Action>) {
        if self.action == action {
            return;
        }
        self.action = action;
        if self.comp.is_some() {
            self.refresh_candidates();
        }
    }

    pub fn export_user(&self) -> String {
        self.user.read().unwrap_or_else(|p| p.into_inner()).export()
    }

    pub fn import_user(&mut self, text: &str) {
        self.user
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .import(text);
    }

    /// 清空本机学习结果;设置页「重置个性化」与实验共用。
    pub fn reset_user(&self) {
        self.user.write().unwrap_or_else(|p| p.into_inner()).reset();
    }

    /// 模糊组的当前有效学习次数,设置页展示与 E2E 断言用。
    pub fn group_stats(&self) -> Vec<(&'static str, u32)> {
        self.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .group_stats()
    }
}

#[cfg(test)]
#[path = "recent_learning_tests.rs"]
mod recent_learning_tests;

#[cfg(test)]
mod predict_tests {
    use super::*;
    use crate::Event;

    fn engine() -> Engine {
        let words = "今天\t9000\tjin'tian\n天气\t8000\ttian'qi\n很好\t7000\then'hao\n";
        let (dict, bad) = lueying_dict::Dictionary::from_text(words);
        assert_eq!(bad, 0);
        Engine::new(Arc::new(dict), Config::default())
    }

    fn commit(engine: &mut Engine, keys: &str) -> String {
        for c in keys.chars() {
            engine.process(Key::Letter(c));
        }
        engine
            .process(Key::Space)
            .into_iter()
            .find_map(|event| match event {
                Event::Commit(text) => Some(text),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn suggestions_are_available_right_after_commit() {
        let mut engine = engine();
        // 同一词序走两遍：转移证据达到联想门槛后，上屏「今天」立刻能给出「天气」。
        for _ in 0..2 {
            assert_eq!(commit(&mut engine, "jintian"), "今天");
            assert_eq!(commit(&mut engine, "tianqi"), "天气");
        }
        assert_eq!(commit(&mut engine, "jintian"), "今天");
        let suggestions = engine.predict_next(3);
        assert_eq!(
            suggestions.first().map(|word| word.text.as_str()),
            Some("天气")
        );
        assert_eq!(
            suggestions.first().and_then(|word| word.key.as_deref()),
            Some("tian'qi")
        );
    }
}
