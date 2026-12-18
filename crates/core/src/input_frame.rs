//! 输入证据视图:原始击键、方案展开、音节图分析与输入意图信号。
//!
//! 蓝图 6.1 的 `InputFrame` 是候选池之前的唯一输入证据入口。同一次按键的音节图
//! 只建一次:英文判断、中文解码和纠错共用同一份 `channel::Lattice`(6.2),
//! 本类型只保留分析结论与位置映射,不在按键之间持有整份音节图。
//!
//! 双拼等方案先展开成规范全拼:中文读法分析用 `query`,英文召回仍用 `raw`
//! (见 6.2 的小鹤 `code → 错的 / code` 用例)。两侧上下文分别保存,右文在
//! Phase 1 还没有采集入口,固定为 `None`。
//!
//! 候选池建立后由 [`InputFrame::observe_pool`] 补齐词典与英文命中类信号;
//! Phase 2 起每次发布前都会调用它,供确定性语言仲裁与诊断共用。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lueying_ranking::{
    CandidatePool, Language, PoolRevision, ReadingKind, Source, SurroundingContext,
};

use crate::channel::Lattice;

/// 一次按键的输入证据快照。
#[derive(Clone, Debug)]
pub struct InputFrame {
    /// 用户实际敲下的原始输入(小写字母、隔音符与方案符号键)。
    pub raw: String,
    /// 方案展开后的规范全拼;全拼方案与 `raw` 相同。
    pub query: String,
    /// 当前输入方案 id(如 `full`、`xiaohe`)。
    pub scheme_id: String,
    /// 查询串每个字节边界对应的原始击键边界。
    pub raw_at: Vec<usize>,
    /// 规范音节边界,口径与 `channel::canonical_bounds` 相同。
    pub canonical_bounds: Vec<bool>,
    /// 与具体候选无关的输入级信号。
    pub signals: InputSignals,
    /// 光标两侧正文。左文与右文分别保存,右文未知与确认为空严格区分。
    pub context: SurroundingContext,
    /// 本次输入对应的候选池版本。
    pub revision: PoolRevision,
    /// 原始击键边界 → 查询串边界;把候选消费位置映射回规范串。
    raw_to_query: Vec<usize>,
    /// 已物化页的封口身份;只有经 [`MaterializedPage`] 落位的页才带。
    seal: Option<PageSealStamp>,
    /// 策略单调代;同一引擎的帧克隆共享这一份显式计数,不靠指针/哈希。
    policy_epoch: PolicyEpochCell,
}

/// 一次策略代次推进的显式状态。
#[derive(Debug)]
struct PolicyEpoch {
    generation: u64,
    snapshot: SealPolicy,
}

/// 帧内共享的策略单调代。
///
/// `Arc<Mutex<...>>` 让同一引擎的帧、已发布帧与锁外冻结页看到同一个计数;
/// 比较的是 [`SealPolicy`] 的真实字段,不是指针或局部哈希。每次观察时若
/// 策略快照变了就推进一格,因此策略代次只增不减。
#[derive(Clone, Debug)]
struct PolicyEpochCell(Arc<Mutex<PolicyEpoch>>);

impl Default for PolicyEpochCell {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(PolicyEpoch {
            generation: 0,
            snapshot: SealPolicy::default(),
        })))
    }
}

impl PolicyEpochCell {
    fn generation(&self, current: SealPolicy) -> u64 {
        let mut epoch = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if epoch.snapshot != current {
            epoch.generation = epoch.generation.saturating_add(1);
            epoch.snapshot = current;
        }
        epoch.generation
    }

    fn inherit(&mut self, previous: Option<&InputFrame>) {
        if let Some(previous) = previous {
            self.0 = Arc::clone(&previous.policy_epoch.0);
        }
    }
}

/// 一页已经落位的固定身份。
///
/// 只装值,不装指针:令牌里的七项代次、实例号、请求序号与可见代就是发布
/// 页的全部身份。诊断与 R15S 的动作表只读这里,不再用候选文字反推页代。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageSealStamp {
    /// 建立这一页时的封口令牌。
    pub token: SealContextToken,
    /// 这一页是否是增强页(`false` 表示基础页)。
    pub enhanced: bool,
}

/// 封口终检可能发现的一项代次漂移。
///
/// 七项与 Codex §2.12 的封锁面一一对应:会话、输入、锚点、上下文、隐私、
/// 记忆、策略。顺序就是终检顺序,报告与测试只引用稳定标签。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SealDrift {
    /// 管道会话或会话实例换了(重连)。
    Session,
    /// 组合原文/候选池版本换了(新键覆盖旧键)。
    Input,
    /// 上下文锚点换了(光标、选区、局部提交)。
    Anchor,
    /// 上下文采集序号或焦点代次换了。
    Context,
    /// 隐私代次换了。
    Privacy,
    /// 个人记忆版本换了。
    Memory,
    /// 发布策略(页大小、意图相关配置、屏蔽视图等)换了。
    Policy,
}

impl SealDrift {
    /// 稳定的匿名原因码。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Input => "input",
            Self::Anchor => "anchor",
            Self::Context => "context",
            Self::Privacy => "privacy",
            Self::Memory => "memory",
            Self::Policy => "policy",
        }
    }

    /// 七项代次的固定序号;报告按它排序。
    pub const fn ordinal(self) -> u8 {
        match self {
            Self::Session => 0,
            Self::Input => 1,
            Self::Anchor => 2,
            Self::Context => 3,
            Self::Privacy => 4,
            Self::Memory => 5,
            Self::Policy => 6,
        }
    }

    /// 这一项漂移之后,基础页是否还属于「当前输入」。
    ///
    /// 会话/输入变了说明这一帧已经不属于新键,基础页也不能再封;其他项只
    /// 推翻增强页,同一输入的基础页仍是安全页。
    pub const fn replaces_input(self) -> bool {
        matches!(self, Self::Session | Self::Input)
    }
}

/// 一次封口终检可以核验的全部代次。
///
/// 这是**值**:锁外草案构建时拍一份,锁内终检时再拍一份,逐项比较。字段全部
/// 是匿名计数/身份号,不含任何正文。`session_id`/`incarnation` 为 0 表示引擎
/// 本地路径(没有管道会话,例如核心内直接调用的同步发布)。
///
/// 上下文代次由上下文采集序号与焦点代次一起决定:两者任一变化都意味着
/// 屏幕上的上下文已经不是草案构建时的那一份。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SealGenerations {
    /// 管道会话号。
    pub session_id: u64,
    /// 会话实例世代号(重连后换新)。
    pub incarnation: u64,
    /// 显式实例号;与 `incarnation` 分开携带,锁外草案与锁内终检逐值比较。
    pub instance: u64,
    /// 输入代次:引擎候选版本(组合原文与候选池同步)。
    pub input_gen: u64,
    /// 显式请求序号;同一会话里只增不回退,专门挡住 ABA。
    pub seq: u64,
    /// 锚点代次:上下文锚点版本。
    pub anchor_gen: u64,
    /// 上下文代次:采集序号与焦点代次折叠后的稳定值。
    pub context_gen: u64,
    /// 上下文采集序号(显式值,不只用折叠值比较)。
    pub context_sequence: u64,
    /// 焦点/上下文代次(显式值,不只用折叠值比较)。
    pub context_epoch: u64,
    /// 调用方传入的可见代;只比较值,不用指针或局部哈希替代。
    pub visible_gen: u64,
    /// 隐私代次。
    pub privacy_gen: u64,
    /// 记忆代次:个人词库版本与新索引修订的折叠值。
    pub memory_gen: u64,
    /// 个人词库版本(显式值,不只用折叠值比较)。
    pub memory_revision: u64,
    /// 新记忆索引修订(显式值,不只用折叠值比较)。
    pub memory_index_revision: u64,
    /// 策略单调代。
    pub policy_gen: u64,
    /// 策略显式快照;与 `policy_gen` 一起构成策略维。
    pub policy: SealPolicy,
}

impl SealGenerations {
    /// 折叠上下文采集序号与焦点代次。
    pub const fn context_generation(sequence: u64, epoch: u64) -> u64 {
        // 两个 u64 的稳定混合:顺序固定,不依赖哈希种子,跨进程可复现。
        let mut value = sequence.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ epoch.rotate_left(32);
        value ^= value >> 30;
        value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value ^= value >> 27;
        value = value.wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }

    /// 第一项不一致的代次;全部一致返回 `None`。
    ///
    /// 顺序固定为会话、输入、锚点、上下文、隐私、记忆、策略:同一轮里多项
    /// 同时漂移时报告最靠近「换键」的那一项,重连永远优先于同实例内漂移。
    pub fn first_mismatch(&self, live: &Self) -> Option<SealDrift> {
        if self.session_id != live.session_id
            || self.incarnation != live.incarnation
            || self.instance != live.instance
        {
            return Some(SealDrift::Session);
        }
        if self.input_gen != live.input_gen || self.seq != live.seq {
            return Some(SealDrift::Input);
        }
        if self.anchor_gen != live.anchor_gen {
            return Some(SealDrift::Anchor);
        }
        if self.context_gen != live.context_gen
            || self.visible_gen != live.visible_gen
            || self.context_sequence != live.context_sequence
            || self.context_epoch != live.context_epoch
        {
            return Some(SealDrift::Context);
        }
        if self.privacy_gen != live.privacy_gen {
            return Some(SealDrift::Privacy);
        }
        if self.memory_gen != live.memory_gen
            || self.memory_revision != live.memory_revision
            || self.memory_index_revision != live.memory_index_revision
        {
            return Some(SealDrift::Memory);
        }
        if self.policy_gen != live.policy_gen || self.policy != live.policy {
            return Some(SealDrift::Policy);
        }
        None
    }

    /// 七项代次是否完全一致。
    pub fn matches(&self, live: &Self) -> bool {
        self.first_mismatch(live).is_none()
    }
}

/// 发布策略的显式快照。
///
/// 终检比较的是这些真实字段,不是指针、`Arc` 地址或临时哈希。策略只改
/// 页布局、意图相关开关或记忆暴露时,候选版本可能不变,但旧草案必须因为
/// 这一份快照变化而作废。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SealPolicy {
    /// 页大小。
    pub page_size: u64,
    /// 中文标点开关。
    pub chinese_punct: bool,
    /// 当前学习开关。
    pub learning: bool,
    /// 新记忆索引读取开关。
    pub expose_new_memory: bool,
    /// 长期记忆词级收益开关。
    pub long_term_word: bool,
    /// 长期记忆转移收益开关。
    pub long_term_transitions: bool,
    /// 长期记忆构造短语收益开关。
    pub long_term_constructed: bool,
    /// 长期记忆域自动提升开关。
    pub long_term_domain: bool,
    /// 是否存在整词屏蔽视图。
    pub word_mask: bool,
    /// 当前是否有整串动作绑定。
    pub action: bool,
    /// 已注册功能模块条数。
    pub modules: u64,
    /// 当前输入方案 id;`&'static str` 只比较内容,不比较地址。
    pub scheme_id: &'static str,
}

/// 一次封口的完整上下文令牌:七项代次 + 单一单调截止线。
///
/// 令牌由请求入口一次构造,锁外草案构建与锁内终检读的是同一份值。截止线
/// 只有一个来源(请求起点 + 唯一窗口),任何一层都不得在这里重新发一窗。
///
/// `instance`、`seq`、`visible_gen` 是显式携带的页身份字段:实例号与请求
/// 序号由调用方(批 C)传入,可见代也由调用方传入。它们分别折进会话维、
/// 输入维与上下文维,七维比较顺序保持不变。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SealContextToken {
    generations: SealGenerations,
    deadline: Instant,
}

impl SealContextToken {
    /// 用代次快照与绝对截止线建立令牌。
    pub const fn new(generations: SealGenerations, deadline: Instant) -> Self {
        Self {
            generations,
            deadline,
        }
    }

    /// 显式携带实例号、请求序号与可见代建立令牌。
    ///
    /// 这三个值同时写进 [`SealGenerations`],锁外草案与锁内终检看到的是
    /// 同一份值;调用方不需要再维护第二套身份。
    pub const fn new_with_identity(
        generations: SealGenerations,
        instance: u64,
        seq: u64,
        visible_gen: u64,
        deadline: Instant,
    ) -> Self {
        let mut generations = generations;
        generations.instance = instance;
        generations.seq = seq;
        generations.visible_gen = visible_gen;
        Self {
            generations,
            deadline,
        }
    }

    /// 七项代次快照。
    pub const fn generations(self) -> SealGenerations {
        self.generations
    }

    /// 显式实例号。
    pub const fn instance(self) -> u64 {
        self.generations.instance
    }

    /// 显式实例号(协议命名别名)。
    pub const fn instance_gen(self) -> u64 {
        self.instance()
    }

    /// 显式请求序号。
    pub const fn seq(self) -> u64 {
        self.generations.seq
    }

    /// 显式请求序号(协议命名别名)。
    pub const fn request_seq(self) -> u64 {
        self.seq()
    }

    /// 调用方传入的可见代。
    pub const fn visible_gen(self) -> u64 {
        self.generations.visible_gen
    }

    /// 调用方传入的可见代(别名)。
    pub const fn visible_generation(self) -> u64 {
        self.visible_gen()
    }

    /// 策略单调代。与 [`Self::policy`] 一起构成策略维。
    pub const fn policy_generation(self) -> u64 {
        self.generations.policy_gen
    }

    /// 策略单调代(别名)。
    pub const fn policy_gen(self) -> u64 {
        self.policy_generation()
    }

    /// 策略显式快照。
    pub const fn policy(self) -> SealPolicy {
        self.generations.policy
    }

    /// 单一单调截止线。
    pub const fn deadline(self) -> Instant {
        self.deadline
    }

    /// 是否已经越过最终截止线。`<=` 才算按时:恰好落在截止点上仍可发布。
    pub fn expired_at(self, now: Instant) -> bool {
        now > self.deadline
    }

    /// 距离最终截止线还剩多久;已越线返回零。
    pub fn remaining(self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// 与活代次比较;一致返回 `None`。
    pub fn drift(self, live: &SealGenerations) -> Option<SealDrift> {
        self.generations.first_mismatch(live)
    }

    /// 引擎本地路径(没有管道会话与真实窗口)用的令牌:代次照拍、截止线
    /// 远到不会触发。同步发布入口不需要竞争窗口,但值对象保持同一种形状。
    pub fn engine_local(generations: SealGenerations, now: Instant) -> Self {
        let deadline = now
            .checked_add(Duration::from_secs(24 * 60 * 60))
            .unwrap_or(now);
        Self::new(generations, deadline)
    }
}

/// 与具体候选无关的输入信号。
///
/// 分析阶段能确定的字段在这里直接给出;需要完整候选池的字段(词典命中与英文
/// 命中)由 [`InputFrame::observe_pool`] 写入,默认值表示「尚未观察」。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputSignals {
    /// 整串能按完整拼音读完。
    pub complete_full_pinyin: bool,
    /// 整串恰好是一个完整音节。
    pub single_full_syllable: bool,
    /// 只用完整音节读完整串的路径数(饱和到 `u16::MAX`)。
    pub full_pinyin_paths: u16,

    /// 存在一条含简拼单元的完整读法。
    pub has_abbreviation_path: bool,
    /// 字面全拼/简拼读法拿到词典命中(不含模糊、手误、补全)。
    pub has_literal_chinese_hit: bool,
    /// 存在有词典依据的整词读法。
    pub has_backed_chinese_word: bool,

    /// 精确中文读法里最高的词典词频。
    pub best_exact_chinese_freq: u64,
    /// 精确中文读法的条数(饱和到 `u16::MAX`)。
    pub exact_chinese_count: u16,

    /// 英文整词精确命中。
    pub has_english_exact: bool,
    /// 英文前缀补全命中。
    pub has_english_prefix: bool,

    /// 当前串命中快捷模块触发。
    pub quick_trigger: bool,
    /// 当前串正在使用辅助码过滤。
    pub auxiliary_active: bool,
    /// 词典资产处于降级状态。核心当前没有降级标志;由资产层在 Phase 3/7 写入。
    pub dictionary_degraded: bool,
}

/// 构建输入证据所需的全部原始参数。
pub(crate) struct FrameInput<'a> {
    pub raw: &'a str,
    pub query: &'a str,
    pub scheme: &'a str,
    pub raw_at: &'a [usize],
    pub raw_to_query: &'a [usize],
    pub context: &'a SurroundingContext,
    pub revision: PoolRevision,
    pub quick_trigger: bool,
}

// ---------------------------------------------------------------------------
// 封口值对象:不可变基础页、锁外草案、七项代次令牌与最终换页槽。
//
// 这些类型必须同时被 core 内部(物化与换页)和常驻服务(排队、评分、最终
// 换页)使用;本次写边界里只有 `input_frame` 是 core 的公开模块,所以跨包
// 可见的封口值对象集中放在这里。它们不含任何正文以外的私有状态,也不改变
// 既有输入证据的类型与语义。
// ---------------------------------------------------------------------------

/// 协作取消令牌:一次按键的排队、评分与锁外草案工作只在当前键仍有效时继续。
///
/// 令牌是廉价共享句柄:新键到达时请求入口把旧令牌置位,旧任务在下一个检查点
/// 立刻停下,不等自己跑完。检查点只读一个原子位,不阻塞、不加锁。
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// 新建未取消的令牌。
    pub fn new() -> Self {
        Self::default()
    }

    /// 置位;之后所有持有同一令牌的克隆都看到已取消。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// 是否已经取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// 检查点:已取消时返回 [`Cancelled`]。
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// 协作取消在检查点生效;调用方丢弃草案,不发布任何页。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Cancelled;

/// 一次按键的不可变基础页:候选池、原始候选、上下文与身份一次构造完即冻结。
///
/// 增强草案只读它,两条路**不共享任何可变状态**:载荷装进本对象后只经 `&`
/// 访问,别的持有者即使拿到了旧句柄,`Arc::make_mut` 也只会写时复制,改不到
/// 这里。因此锁外草案无论怎么构造、甚至 panic,基础页与引擎内状态都完好。
#[derive(Clone, Debug)]
pub struct ImmutableBasePage {
    data: Arc<crate::publication::PendingRankingFrameData>,
    token: SealContextToken,
}

impl ImmutableBasePage {
    /// 把一次重算的帧冻结成不可变基础页。只加一个 `Arc`,不复制载荷。
    pub fn freeze(frame: crate::publication::PendingRankingFrame, token: SealContextToken) -> Self {
        Self {
            data: frame.into_shared(),
            token,
        }
    }

    /// 本基础页的封口令牌(七项代次 + 单一截止线)。
    pub fn token(&self) -> SealContextToken {
        self.token
    }

    /// 再取一个帧句柄(只加一个 `Arc`)。
    pub fn frame(&self) -> crate::publication::PendingRankingFrame {
        crate::publication::PendingRankingFrame::from_shared(Arc::clone(&self.data))
    }

    /// 把基础页冻结成完全脱离活引擎的 [`FrozenInput`]。
    pub fn freeze_for_seal(&self, token: SealContextToken) -> FrozenInput {
        FrozenInput::freeze(self.frame(), token)
    }

    /// 帧的输入代次;终检时用它核对草案与基础页是同一帧。
    pub fn input_gen(&self) -> u64 {
        self.data.engine_revision
    }
}

/// 已物化的发布页:候选名单、隐藏名单、页内身份与追踪记录都已就绪。
///
/// 物化(融合、排序、预算与剪枝)全部在锁外完成。落位只做 `Vec` 指针交换与
/// 几个标量赋值,不逐条搬候选,因此锁内成本与候选条数无关(O(1))。
pub struct MaterializedPage {
    pub(crate) token: SealContextToken,
    pub(crate) pipeline: crate::publication::FramePipeline,
    pub(crate) candidates: Vec<crate::query::Candidate>,
    pub(crate) hidden: Vec<crate::query::Candidate>,
    pub(crate) hidden_reasons: Vec<crate::trace::LossReason>,
    pub(crate) frame: crate::publication::PendingRankingFrame,
    pub(crate) segment_spans: Option<Vec<(usize, usize)>>,
    /// 追踪记录;只在开启追踪时填充,关闭时为零开销。
    pub(crate) trace: Option<PageTrace>,
    /// 落位时要换进引擎的输入证据副本。物化时先克隆好,锁内只移动不深拷贝。
    pub(crate) installed_frame: Option<InputFrame>,
    /// 锁外预建的索引与只读视图;同步短路径可以不带。
    pub(crate) aux: Option<Box<PageAux>>,
    /// 这一页是否是增强页。
    pub(crate) enhanced: bool,
}

impl std::fmt::Debug for MaterializedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaterializedPage")
            .field("input_gen", &self.token.generations().input_gen)
            .field("candidates", &self.candidates.len())
            .field("hidden", &self.hidden.len())
            .field("enhanced", &self.enhanced)
            .finish()
    }
}

impl MaterializedPage {
    /// 本页的封口令牌。
    pub fn token(&self) -> SealContextToken {
        self.token
    }

    /// 本页构建时的输入代次。
    pub fn input_gen(&self) -> u64 {
        self.token.generations().input_gen
    }

    /// 发布名单条数。
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    /// 发布名单是否为空。
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// 发布后屏幕上的第一名(诊断用)。
    pub fn top1(&self) -> Option<&str> {
        self.candidates
            .first()
            .map(|candidate| candidate.text.as_str())
    }

    /// 锁外预建的页索引;同步短路径没有时返回 `None`。
    pub fn index(&self) -> Option<&PageIndex> {
        self.aux.as_deref().map(|aux| &aux.index)
    }

    /// 锁外预建的只读发布视图;同步短路径没有时返回 `None`。
    pub fn view(&self) -> Option<&PageView> {
        self.aux.as_deref().map(|aux| &aux.view)
    }

    /// 这一页是不是增强页。
    pub fn enhanced(&self) -> bool {
        self.enhanced
    }

    /// 发布名单只读视图。
    pub fn candidates(&self) -> &[crate::query::Candidate] {
        &self.candidates
    }

    /// 隐藏名单只读视图。
    pub fn hidden(&self) -> &[crate::query::Candidate] {
        &self.hidden
    }

    /// 与隐藏名单对齐的理由。
    pub fn hidden_reasons(&self) -> &[crate::trace::LossReason] {
        &self.hidden_reasons
    }

    /// 当前页动作的全身份。
    ///
    /// 优先读锁外预建索引;没有索引时按候选表现算(诊断路径,不在锁内
    /// 调用)。返回的每一条都带精确文本、消费跨度与动作 id,供 R15S 直接
    /// 构造 v6 动作表。
    pub fn page_identity(
        &self,
        page: usize,
        page_size: usize,
        highlight: usize,
    ) -> CurrentPageIdentity {
        let actions = match self.index() {
            Some(index) => index.entries().to_vec(),
            None => page_entries(&self.candidates),
        };
        CurrentPageIdentity {
            token: Some(self.token),
            generations: self.token.generations(),
            page_id: page_id_of(self.token),
            action_version: self.token.generations().input_gen,
            page,
            page_size,
            highlight,
            candidate_count: actions.len(),
            hidden_count: self.hidden.len(),
            enhanced: self.enhanced,
            sealed: true,
            actions,
        }
    }
}

/// 落位时换下来的旧页。
///
/// `install_prepared` **只**做固定数 `mem::swap`/标量搬移,把旧页原样装进
/// 本对象返回。调用方必须在释放页锁之后再让它析构,这样旧候选的深释放
/// 不会进入临界区。
#[derive(Debug, Default)]
pub struct RetiredPage {
    /// 换下来的旧发布名单。
    pub candidates: Vec<crate::query::Candidate>,
    /// 换下来的旧隐藏名单。
    pub hidden: Vec<crate::query::Candidate>,
    /// 与旧隐藏名单对齐的理由。
    pub hidden_reasons: Vec<crate::trace::LossReason>,
    /// 换下来的旧输入证据。
    pub input_frame: Option<InputFrame>,
    /// 换下来的旧已发布帧。
    pub rank_frame: Option<crate::publication::PendingRankingFrame>,
    /// 换下来的旧音节切分。
    pub segment_spans: Option<Vec<(usize, usize)>>,
    /// 预物化时未被选中的另一页。与旧页一起在锁外析构,不占用 critical section。
    pub unused: Option<MaterializedPage>,
}

impl RetiredPage {
    /// 旧发布名单条数。
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    /// 旧发布名单是否为空。
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

/// 一条页内动作的精确身份。
///
/// 文本、消费跨度、UTF-16 长度与动作 id 都是精确值;R15S 不再从候选文字
/// 反查或猜测,字段不全时直接拒绝动作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageEntry {
    /// 页内/全局序号(0 基)。
    pub ordinal: usize,
    /// 精确显示文本。
    pub text: String,
    /// 动作候选要执行的完整命令 id;普通候选为空。
    pub action: Option<String>,
    /// 精确召回来源;模块生成项会写明来源,普通词典项为 `None`。
    pub source: Option<lueying_ranking::Source>,
    /// 吃掉的音节数。
    pub consume: usize,
    /// 原始击键上的字节跨度。
    pub spans: Vec<(usize, usize)>,
    /// 文本 UTF-16 长度(宿主动作消费跨度)。
    pub utf16_len: usize,
    /// 是否覆盖整个组合。
    pub full: bool,
    /// 是否人工置顶。
    pub pinned: bool,
    /// 是否模块生成的快捷项。
    pub quick: bool,
    /// 是否禁止学习(动作、表情、字面原文等)。
    pub no_learn: bool,
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

pub(crate) fn page_entry(ordinal: usize, candidate: &crate::query::Candidate) -> PageEntry {
    PageEntry {
        ordinal,
        text: candidate.text.clone(),
        action: candidate.action.clone(),
        source: candidate.source,
        consume: candidate.consume,
        spans: candidate.spans.clone(),
        utf16_len: utf16_len(&candidate.text),
        full: candidate.full,
        pinned: candidate.pinned,
        quick: candidate.quick,
        no_learn: candidate.no_learn,
    }
}

pub(crate) fn page_entries(candidates: &[crate::query::Candidate]) -> Vec<PageEntry> {
    candidates
        .iter()
        .enumerate()
        .map(|(ordinal, candidate)| page_entry(ordinal, candidate))
        .collect()
}

/// 锁外预建的页索引:精确文本、页槽与动作的可 O(1) 查找视图。
#[derive(Clone, Debug, Default)]
pub struct PageIndex {
    entries: Arc<[PageEntry]>,
    by_text: BTreeMap<String, Vec<usize>>,
    page_size: usize,
    page_count: usize,
    action_count: usize,
}

impl PageIndex {
    pub(crate) fn build(candidates: &[crate::query::Candidate], page_size: usize) -> Self {
        let entries: Arc<[PageEntry]> = page_entries(candidates).into();
        let mut by_text: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for entry in entries.iter() {
            by_text
                .entry(entry.text.clone())
                .or_default()
                .push(entry.ordinal);
        }
        let page_size = page_size.max(1);
        let page_count = entries.len().div_ceil(page_size);
        let action_count = entries
            .iter()
            .filter(|entry| entry.action.is_some())
            .count();
        Self {
            entries,
            by_text,
            page_size,
            page_count,
            action_count,
        }
    }

    /// 全部页内动作。
    pub fn entries(&self) -> &[PageEntry] {
        &self.entries
    }

    /// 动作条数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否没有动作。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 页大小。
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// 页数。
    pub fn page_count(&self) -> usize {
        self.page_count
    }

    /// 带动作 id 的候选条数。
    pub fn action_count(&self) -> usize {
        self.action_count
    }

    /// 按精确文本查第一条序号。
    pub fn first_index_of(&self, text: &str) -> Option<usize> {
        self.by_text
            .get(text)
            .and_then(|slots| slots.first().copied())
    }

    /// 按精确文本查全部序号。
    pub fn indices_of(&self, text: &str) -> &[usize] {
        self.by_text.get(text).map_or(&[], Vec::as_slice)
    }

    /// 按页号与页内槽位取动作。
    pub fn slot(&self, page: usize, slot: usize) -> Option<&PageEntry> {
        if slot >= self.page_size {
            return None;
        }
        let index = page.saturating_mul(self.page_size).saturating_add(slot);
        self.entries.get(index)
    }

    /// 取某一页的动作切片。
    pub fn page_entries(&self, page: usize) -> &[PageEntry] {
        let start = page.saturating_mul(self.page_size);
        let end = start.saturating_add(self.page_size).min(self.entries.len());
        self.entries.get(start..end).unwrap_or(&[])
    }

    /// 按全局序号取动作。
    pub fn resolve(&self, index: usize) -> Option<&PageEntry> {
        self.entries.get(index)
    }
}

/// 锁外预建的只读发布视图。
#[derive(Clone, Debug, Default)]
pub struct PageView {
    seal: Option<SealContextToken>,
    enhanced: bool,
    page_size: usize,
    page_count: usize,
    hidden_count: usize,
    entries: Arc<[PageEntry]>,
}

impl PageView {
    fn build(
        candidates: &[crate::query::Candidate],
        hidden: usize,
        page_size: usize,
        token: SealContextToken,
        enhanced: bool,
    ) -> Self {
        let entries: Arc<[PageEntry]> = page_entries(candidates).into();
        let page_size = page_size.max(1);
        Self {
            seal: Some(token),
            enhanced,
            page_size,
            page_count: entries.len().div_ceil(page_size),
            hidden_count: hidden,
            entries,
        }
    }

    /// 本视图对应的封口令牌。
    pub fn token(&self) -> Option<SealContextToken> {
        self.seal
    }

    /// 是否增强页。
    pub fn enhanced(&self) -> bool {
        self.enhanced
    }

    /// 页大小。
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// 页数。
    pub fn page_count(&self) -> usize {
        self.page_count
    }

    /// 隐藏名单条数。
    pub fn hidden_count(&self) -> usize {
        self.hidden_count
    }

    /// 只读动作表。
    pub fn entries(&self) -> &[PageEntry] {
        &self.entries
    }
}

/// 物化页的锁外附件:索引与只读视图。
#[derive(Debug)]
pub(crate) struct PageAux {
    pub(crate) index: PageIndex,
    pub(crate) view: PageView,
}

/// 一页动作的完整身份;R15S 读取当前页时使用。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CurrentPageIdentity {
    /// 建立这一页时的封口令牌;旧同步基础页没有显式令牌时为 `None`。
    pub token: Option<SealContextToken>,
    /// 七项代次快照。
    pub generations: SealGenerations,
    /// 服务端页号(这里取可见代,调用方可再按会话映射)。
    pub page_id: u64,
    /// 动作版本:输入代次。
    pub action_version: u64,
    /// 当前页号。
    pub page: usize,
    /// 页大小。
    pub page_size: usize,
    /// 高亮序号。
    pub highlight: usize,
    /// 动作条数。
    pub candidate_count: usize,
    /// 隐藏名单条数。
    pub hidden_count: usize,
    /// 是否增强页。
    pub enhanced: bool,
    /// 是否已经封口。
    pub sealed: bool,
    /// 精确动作表。
    pub actions: Vec<PageEntry>,
}

impl CurrentPageIdentity {
    /// 当前页的动作切片(R15S 可直接按页构造 v6 动作表)。
    pub fn page_actions(&self) -> &[PageEntry] {
        let start = self.page.saturating_mul(self.page_size.max(1));
        let end = start
            .saturating_add(self.page_size.max(1))
            .min(self.actions.len());
        self.actions.get(start..end).unwrap_or(&[])
    }
}

fn page_id_of(token: SealContextToken) -> u64 {
    if token.visible_gen() != 0 {
        token.visible_gen()
    } else {
        token.generations().input_gen
    }
}

/// 落位前记下的追踪阶段;真正的追踪器写入发生在换页之后。
#[derive(Debug, Default)]
pub(crate) struct PageTrace {
    /// 模型决策阶段:(池内文本, 参与打分的 ID, 融合后的顺序)。
    pub(crate) model_decision: Option<(Vec<String>, Vec<usize>, Vec<usize>)>,
}

/// 已冻结输入:独立拥有帧载荷、令牌与基础分,不借用活引擎。
///
/// 帧载荷经 `Arc` 持有;`PendingRankingFrameData` 的所有写入口都是写时复制,
/// 引擎之后推进版本或换帧都不会改到这里。因此 `build_draft` 可以丢掉引擎
/// 引用,在任意线程上构造基础页与增强页。
#[derive(Clone, Debug)]
pub struct FrozenInput {
    frame: crate::publication::PendingRankingFrame,
    token: SealContextToken,
    base_scores: Option<Vec<(lueying_ranking::CandidateId, f64)>>,
    trace: bool,
}

impl FrozenInput {
    /// 冻结一帧。只加一个 `Arc` 句柄,不深拷贝候选。
    pub fn freeze(frame: crate::publication::PendingRankingFrame, token: SealContextToken) -> Self {
        Self {
            frame,
            token,
            base_scores: None,
            trace: false,
        }
    }

    /// 冻结一帧并独立复制整份载荷;引擎侧之后连句柄都不再共享。
    pub fn freeze_owned(
        frame: crate::publication::PendingRankingFrame,
        token: SealContextToken,
    ) -> Self {
        let owned = crate::publication::PendingRankingFrame::new((*frame).clone());
        Self::freeze(owned, token)
    }

    /// 预置基础页分级长期收益(由引擎在冻结时算好)。
    pub fn with_base_scores(
        mut self,
        scores: Option<Vec<(lueying_ranking::CandidateId, f64)>>,
    ) -> Self {
        self.base_scores = scores;
        self
    }

    /// 预置追踪开关;关闭时草案不构造任何追踪记录。
    pub fn with_trace(mut self, enabled: bool) -> Self {
        self.trace = enabled;
        self
    }

    /// 本帧的封口令牌。
    pub fn token(&self) -> SealContextToken {
        self.token
    }

    /// 本帧的身份。
    pub fn frame_identity(&self) -> lueying_ranking::FrameIdentity {
        self.frame.frame_identity()
    }

    /// 只读帧句柄(仍是一份独立 `Arc`)。
    pub fn frame(&self) -> crate::publication::PendingRankingFrame {
        self.frame.clone()
    }

    /// 输入代次。
    pub fn input_gen(&self) -> u64 {
        self.token.generations().input_gen
    }

    /// 锁外预建基础/增强完整页、索引、trace 与只读视图。
    ///
    /// `scores` 是已经完成的融合顺序;空/缺省表示没有可用增强,只返回
    /// 基础页。构建只读本对象,不借活引擎,也不会写回引擎或基础页。
    pub fn build_draft(
        &self,
        scores: Option<&[(lueying_ranking::CandidateId, f64)]>,
        cancel: &CancelToken,
    ) -> Result<PreparedPage, DraftAbort> {
        cancel.check().map_err(|_| DraftAbort::Cancelled)?;
        draft_panic(1);
        let base = materialize_frame(
            &self.frame,
            self.base_scores.as_deref(),
            self.token,
            false,
            None,
            true,
        );
        draft_panic(2);
        cancel.check().map_err(|_| DraftAbort::Cancelled)?;
        let enhanced = match scores {
            Some(scores) if !scores.is_empty() => {
                if !scores_valid(&self.frame, scores) {
                    return Err(DraftAbort::BatchRejected);
                }
                cancel.check().map_err(|_| DraftAbort::Cancelled)?;
                draft_panic(3);
                let trace = self.trace.then(|| trace_plan(&self.frame, scores));
                let page =
                    materialize_frame(&self.frame, Some(scores), self.token, true, trace, true);
                cancel.check().map_err(|_| DraftAbort::Cancelled)?;
                if page.is_empty() {
                    return Err(DraftAbort::EmptyPage);
                }
                draft_panic(4);
                Some(page)
            }
            _ => None,
        };
        draft_panic(5);
        Ok(PreparedPage::new(self.token, base, enhanced))
    }
}

/// 已预物化的一页:基础页与可选增强页一起交付。
///
/// 两个分支共享同一份令牌与同一帧;索引、trace 与只读视图都在锁外建好。
/// 终检失败时调用方只需选择基础页,增强页整份丢弃。
#[derive(Debug)]
pub struct PreparedPage {
    token: SealContextToken,
    base: MaterializedPage,
    enhanced: Option<MaterializedPage>,
    choice: PageChoice,
}

/// 已预物化页的选择。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PageChoice {
    /// 只交基础页。
    #[default]
    Base,
    /// 交增强页;没有增强页时自动退回基础页。
    Enhanced,
}

impl PreparedPage {
    pub(crate) fn new(
        token: SealContextToken,
        base: MaterializedPage,
        enhanced: Option<MaterializedPage>,
    ) -> Self {
        let choice = if enhanced.is_some() {
            PageChoice::Enhanced
        } else {
            PageChoice::Base
        };
        Self {
            token,
            base,
            enhanced,
            choice,
        }
    }

    /// 本页令牌。
    pub fn token(&self) -> SealContextToken {
        self.token
    }

    /// 基础页。
    pub fn base(&self) -> &MaterializedPage {
        &self.base
    }

    /// 增强页。
    pub fn enhanced(&self) -> Option<&MaterializedPage> {
        self.enhanced.as_ref()
    }

    /// 是否有可用增强页。
    pub fn has_enhanced(&self) -> bool {
        self.enhanced.is_some()
    }

    /// 当前选择。
    pub fn choice(&self) -> PageChoice {
        self.choice
    }

    /// 选择基础页。
    pub fn choose_base(&mut self) {
        self.choice = PageChoice::Base;
    }

    /// 选择增强页;没有增强页时返回 `false`,选择保持基础页。
    pub fn choose_enhanced(&mut self) -> bool {
        if self.enhanced.is_some() {
            self.choice = PageChoice::Enhanced;
            true
        } else {
            self.choice = PageChoice::Base;
            false
        }
    }

    /// 当前选中的页。
    pub fn selected(&self) -> &MaterializedPage {
        match self.choice {
            PageChoice::Enhanced => self.enhanced.as_ref().unwrap_or(&self.base),
            PageChoice::Base => &self.base,
        }
    }

    /// 基础页索引。
    pub fn base_index(&self) -> Option<&PageIndex> {
        self.base.index()
    }

    /// 增强页索引。
    pub fn enhanced_index(&self) -> Option<&PageIndex> {
        self.enhanced.as_ref().and_then(MaterializedPage::index)
    }

    /// 基础页只读视图。
    pub fn base_view(&self) -> Option<&PageView> {
        self.base.view()
    }

    /// 增强页只读视图。
    pub fn enhanced_view(&self) -> Option<&PageView> {
        self.enhanced.as_ref().and_then(MaterializedPage::view)
    }

    /// 当前选中页的索引。
    pub fn index(&self) -> Option<&PageIndex> {
        self.selected().index()
    }

    /// 当前选中页的只读视图。
    pub fn view(&self) -> Option<&PageView> {
        self.selected().view()
    }

    /// 当前选中页的动作全身份。
    pub fn page_identity(
        &self,
        page: usize,
        page_size: usize,
        highlight: usize,
    ) -> CurrentPageIdentity {
        self.selected().page_identity(page, page_size, highlight)
    }

    /// 取出选中的页。
    pub fn into_selected(self) -> MaterializedPage {
        let Self {
            base,
            enhanced,
            choice,
            ..
        } = self;
        match choice {
            PageChoice::Enhanced => enhanced.unwrap_or(base),
            PageChoice::Base => base,
        }
    }

    /// 取出增强页;没有时返回 `None`。基础页在返回值里一起交还,避免在
    /// 调用方的锁内析构。
    pub fn split_enhanced(self) -> (MaterializedPage, Option<MaterializedPage>) {
        let Self { base, enhanced, .. } = self;
        (base, enhanced)
    }

    /// 消费成增强草案;没有增强页时返回 `NoUsableBatch`。
    pub fn into_enhanced_draft(self) -> Result<EnhancedPageDraft, DraftAbort> {
        let Self { enhanced, .. } = self;
        enhanced
            .map(EnhancedPageDraft::new)
            .ok_or(DraftAbort::NoUsableBatch)
    }
}

impl From<PreparedPage> for MaterializedPage {
    fn from(prepared: PreparedPage) -> Self {
        prepared.into_selected()
    }
}

/// 落位入口的输入:把选中页与未选中页一起交出来,避免在临界区内析构。
pub trait IntoPreparedPage {
    /// 返回 `(选中页, 未选中页)`。未选中页由 `RetiredPage` 带出锁外。
    fn into_prepared_parts(self) -> (MaterializedPage, Option<MaterializedPage>);
}

impl IntoPreparedPage for MaterializedPage {
    fn into_prepared_parts(self) -> (MaterializedPage, Option<MaterializedPage>) {
        (self, None)
    }
}

impl IntoPreparedPage for PreparedPage {
    fn into_prepared_parts(self) -> (MaterializedPage, Option<MaterializedPage>) {
        let Self {
            base,
            enhanced,
            choice,
            ..
        } = self;
        match choice {
            PageChoice::Enhanced => match enhanced {
                Some(page) => (page, Some(base)),
                None => (base, None),
            },
            PageChoice::Base => (base, enhanced),
        }
    }
}

/// 模块级入口:与 [`FrozenInput::build_draft`] 同一实现。
pub fn build_draft<F>(
    frozen: F,
    scores: Option<&[(lueying_ranking::CandidateId, f64)]>,
    cancel: &CancelToken,
) -> Result<PreparedPage, DraftAbort>
where
    F: std::borrow::Borrow<FrozenInput>,
{
    frozen.borrow().build_draft(scores, cancel)
}

/// 纯物化:只读帧与分数,完成发布、索引、trace 与只读视图。
///
/// 与唯一发布器共用同一段 `publish_scored`;同步路径与锁外草案不会各写一套
/// 预算/剪枝规则。
pub(crate) fn materialize_frame(
    frame: &crate::publication::PendingRankingFrame,
    scores: Option<&[(lueying_ranking::CandidateId, f64)]>,
    token: SealContextToken,
    enhanced: bool,
    trace: Option<PageTrace>,
    with_aux: bool,
) -> MaterializedPage {
    let (candidates, hidden, hidden_reasons, segment_spans) = match frame.pipeline {
        crate::publication::FramePipeline::Opaque => {
            (frame.raw_candidates.clone(), Vec::new(), Vec::new(), None)
        }
        crate::publication::FramePipeline::Publisher => {
            let published = crate::publication::publish_scored(
                &frame.raw_candidates,
                &frame.pool,
                &frame.policy,
                frame.page_size,
                scores,
            );
            let mut candidates = published.candidates;
            if let Some(head) = candidates.first_mut() {
                head.evidence_anchor = head.full
                    && head.lexical_evidence
                    && (head.words.len() > 1 || head.edits > 0)
                    && !head.no_learn
                    && !head.quick
                    && !head.pinned
                    && !head.rejected
                    && !head.weaker_reading
                    && !head.needs_clause_prefix;
            }
            let spans = candidates
                .first()
                .map(|candidate| candidate.spans.clone())
                .unwrap_or_else(|| frame.segment_fallback().to_vec());
            (
                candidates,
                published.hidden,
                published.hidden_reasons,
                Some(spans),
            )
        }
    };
    let aux = with_aux.then(|| {
        Box::new(PageAux {
            index: PageIndex::build(&candidates, frame.page_size),
            view: PageView::build(&candidates, hidden.len(), frame.page_size, token, enhanced),
        })
    });
    let installed_frame = Some(
        frame
            .input_frame
            .clone()
            .with_seal(PageSealStamp { token, enhanced }),
    );
    MaterializedPage {
        token,
        pipeline: frame.pipeline,
        candidates,
        hidden,
        hidden_reasons,
        frame: frame.clone(),
        segment_spans,
        trace,
        installed_frame,
        aux,
        enhanced,
    }
}

fn scores_valid(
    frame: &crate::publication::PendingRankingFrame,
    scores: &[(lueying_ranking::CandidateId, f64)],
) -> bool {
    scores
        .iter()
        .all(|(id, score)| id.index() < frame.len() && score.is_finite())
}

fn trace_plan(
    frame: &crate::publication::PendingRankingFrame,
    scores: &[(lueying_ranking::CandidateId, f64)],
) -> PageTrace {
    let texts: Vec<String> = frame
        .pool
        .iter()
        .map(|candidate| candidate.text.clone())
        .collect();
    let compared: Vec<usize> = scores.iter().map(|(id, _)| id.index()).collect();
    let mut order = compared.clone();
    let mut seen = vec![false; frame.pool.len()];
    for &index in &order {
        if let Some(slot) = seen.get_mut(index) {
            *slot = true;
        }
    }
    for candidate in frame.pool.iter() {
        if !seen[candidate.id.index()] {
            order.push(candidate.id.index());
        }
    }
    PageTrace {
        model_decision: Some((texts, compared, order)),
    }
}

/// 测试注入点:草案在任意阶段 panic,基础页与冻结输入都不得被改写。
#[cfg(test)]
pub(crate) fn draft_panic(stage: u8) {
    if DRAFT_PANIC_AT.load(Ordering::Acquire) == stage {
        panic!("注入:草案物化第 {stage} 阶段 panic");
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn draft_panic(_stage: u8) {}

#[cfg(test)]
pub(crate) static DRAFT_PANIC_AT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 锁外构建完成的增强页草案。
///
/// 构建路径只读引擎(`&Engine`),不写任何引擎字段:融合、排序与发布页物化
/// 都在锁外完成。锁内只做终检与 O(1) 换页,不会在持锁时跑模型或逐个候选
/// 排序。
#[derive(Debug)]
pub struct EnhancedPageDraft {
    page: MaterializedPage,
}

impl EnhancedPageDraft {
    pub(crate) fn new(page: MaterializedPage) -> Self {
        Self { page }
    }

    /// 本草案的封口令牌。
    pub fn token(&self) -> SealContextToken {
        self.page.token
    }

    /// 构建完成的发布页。
    pub(crate) fn into_page(self) -> MaterializedPage {
        self.page
    }

    /// 草案页的只读视图(诊断)。
    pub fn page(&self) -> &MaterializedPage {
        &self.page
    }
}

/// 没有可用增强草案时的匿名原因;调用方按基础页封口。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DraftAbort {
    /// 帧已经不再对应当前会话状态。
    StaleFrame,
    /// 锁外草案构建被协作取消。
    Cancelled,
    /// 没有合法批次,也没有第一级快速模型。
    NoUsableBatch,
    /// 批次被帧门禁拒绝(空批次/身份不符/非有限分)。
    BatchRejected,
    /// 融合没有产出可发布名单。
    EmptyPage,
}

impl DraftAbort {
    /// 稳定的匿名原因码。
    pub const fn label(self) -> &'static str {
        match self {
            Self::StaleFrame => "stale_frame",
            Self::Cancelled => "cancelled",
            Self::NoUsableBatch => "no_usable_batch",
            Self::BatchRejected => "batch_rejected",
            Self::EmptyPage => "empty_page",
        }
    }
}

/// 放弃增强页、改封基础页的精确原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealFallback {
    /// 压根没有增强草案(评分未按时返回、预算关闭或批次不可用)。
    NoDraft,
    /// 评分按时返回,但等锁/锁内复核越过了最终截止线。
    DeadlineCrossed,
    /// 锁外草案被协作取消。
    Cancelled,
    /// 锁外草案构建 panic:引擎零半截写入。
    DraftPanicked,
    /// 某一项代次漂移。
    Drift(SealDrift),
    /// 事务槽已经不是这个键的 Pending。
    SlotNotPending,
    /// 令牌的请求序号/可见代比已经见过的更旧:ABA 不得回灌旧页。
    StaleSequence,
}

impl SealFallback {
    /// 稳定的匿名原因码。
    pub const fn label(self) -> &'static str {
        match self {
            Self::NoDraft => "no_draft",
            Self::DeadlineCrossed => "deadline_crossed",
            Self::Cancelled => "cancelled",
            Self::DraftPanicked => "draft_panicked",
            Self::Drift(drift) => drift.label(),
            Self::SlotNotPending => "slot_not_pending",
            Self::StaleSequence => "stale_sequence",
        }
    }
}

/// 最后一次锁内终检的结论:唯一允许的动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealVerdict {
    /// 全部通过:增强页恰好换页一次,事务槽记为 `Sealed(Enhanced)`。
    Enhanced,
    /// 放弃草案,只封基础页;基础页如期封口。
    Base(SealFallback),
    /// 基础页自己也在截止线之后才封口:失败指标,绝不隐藏超时。
    BaseOverDeadline(SealFallback),
    /// 当前键已经不属于这一帧:不发布任何页。
    Abandoned(SealFallback),
    /// 已封过口:重复封口被拒,不得二次换页。
    Duplicate,
}

impl SealVerdict {
    /// 本次尝试是否真的换上了增强页。
    pub const fn enhanced(self) -> bool {
        matches!(self, Self::Enhanced)
    }

    /// 本次尝试是否封了基础页(按时或超时)。
    pub const fn sealed_base(self) -> bool {
        matches!(self, Self::Base(_) | Self::BaseOverDeadline(_))
    }

    /// 稳定的匿名结果码。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Enhanced => "enhanced",
            Self::Base(_) => "base",
            Self::BaseOverDeadline(_) => "base_over_deadline",
            Self::Abandoned(_) => "abandoned",
            Self::Duplicate => "duplicate",
        }
    }
}

/// 换页尝试的结果:三种情况必须分开处理。
///
/// 「事务槽已不属本键」与「本键仍有效但这一页不该上」是两件不同的事:
/// 前者一个字节都不许动,后者应当同一次锁内改封基础页,让事务槽成为终态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealSwap {
    /// 换页成功。
    Applied,
    /// 本键仍有效,但这一页被门禁拒绝(展开网格/锚点/版本不符)。
    Rejected,
    /// 事务槽已经不是这个键的 Pending(新键接管/已取消):不发布任何页。
    NotPending,
}

/// 终检看到的活状态;由持锁方实现。
///
/// 终检顺序固定为「时钟 → 七项代次 → 事务槽 → 换页」,全部在同一个槽锁内。
/// 实现方拿到的 `&mut self` 是**唯一**的可写入口:采样活代次与换页不能同时
/// 借用到第二个写者。
pub trait SealTarget {
    /// 锁内采样活代次(必须读最新值,不得用构建草案时的缓存)。
    fn live(&self) -> SealGenerations;

    /// 把已物化页原子换到可见位置,并同时把事务槽记成 `Sealed(Enhanced)`。
    ///
    /// 返回 [`SealSwap::NotPending`] 时调用方一个字节都不得落地;
    /// 返回 [`SealSwap::Rejected`] 时事务槽仍属本键,调用方应改封基础页。
    fn swap_enhanced(&mut self, page: MaterializedPage) -> SealSwap;

    /// 只封基础页(事务槽记成 `Sealed(Base)`)。返回是否真的封上。
    fn seal_base(&mut self) -> bool;

    /// 预物化页的落位入口。
    ///
    /// 默认实现沿用 [`Self::swap_enhanced`],旧同步/服务端目标不需要改。
    /// 新异步路径的目标应覆写它,直接调用
    /// [`crate::Engine::install_prepared`] 并把 [`RetiredPage`] 原样交回调用方,
    /// 让旧页在锁外析构。
    fn swap_prepared(&mut self, page: MaterializedPage) -> (SealSwap, Option<RetiredPage>) {
        (self.swap_enhanced(page), None)
    }

    /// 换页之后可见页的身份:(输入代次, 是否为增强页)。
    ///
    /// 终检用它做换页后的自检:报出来的代次不是草案那一代就证明有人偷偷
    /// 改过可见页,立刻记违约,而不是把违约算成 0。
    fn visible_page(&self) -> Option<(u64, bool)>;
}

/// 封口失败与违约的聚合审计。只含计数,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SealAudit {
    /// 终检次数。
    pub attempts: u64,
    /// 实际换上的增强页数。
    pub sealed_enhanced: u64,
    /// 实际封上的基础页数。
    pub sealed_base: u64,
    /// 基础页在最终截止线之后才封口的次数(失败指标)。
    pub base_over_deadline: u64,
    /// 评分按时返回、但等锁/锁内复核越过最终截止的次数。
    pub late_after_deadline: u64,
    /// 被协作取消而丢弃的草案数。
    pub cancelled: u64,
    /// 草案构建 panic 的次数。
    pub draft_panicked: u64,
    /// 因代次漂移/槽已换主而丢弃的草案数。
    pub rejected_stale: u64,
    /// 因已经封过口而拒绝的重复尝试数。
    pub rejected_duplicate: u64,
    /// 当前键已不属于这一帧而不发布任何页的次数。
    pub abandoned: u64,
    /// **实际违约**:截止线之后才换页的次数,正常路径恒为 0。
    pub late_reorder: u64,
    /// **实际违约**:换页后可见页不是草案这一代的次数,正常路径恒为 0。
    pub stale_apply: u64,
    /// **实际违约**:同一帧二次换页的次数,正常路径恒为 0。
    pub duplicate_commit: u64,
    /// **实际违约**:草案 panic 留下半截状态的次数,正常路径恒为 0。
    pub partial_mutation_on_panic: u64,
}

impl SealAudit {
    /// 四项硬指标全为 0。
    pub const fn is_clean(self) -> bool {
        self.late_reorder == 0
            && self.stale_apply == 0
            && self.duplicate_commit == 0
            && self.partial_mutation_on_panic == 0
    }
}

/// 一次已封口页的身份标记,只用于判重。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SealStamp {
    session_id: u64,
    incarnation: u64,
    instance: u64,
    input_gen: u64,
    seq: u64,
    visible_gen: u64,
    enhanced: bool,
}

#[derive(Default)]
struct SealSlotState {
    sealed: Option<SealStamp>,
    audit: SealAudit,
    cancel: CancelToken,
    /// 已经见过的最大请求序号(0 表示旧路径不携带序号)。
    last_seq: u64,
    /// 已经见过的最大可见代(0 表示调用方未提供)。
    last_visible_gen: u64,
}

/// 每个会话一把的最终封口槽:锁内只做「核验 → O(1) 换页」。
///
/// 槽锁是发布顺序的唯一线性化点:
///
/// * 新键出发(`begin_request`)与最终换页争同一把锁,因此「新键已接管」与
///   「旧页换上去」不可能同时成立;
/// * 锁内先采样时钟,再逐项比较七项代次,最后才让实现方交换指针;
/// * 草案已经构建完成也不构成发布理由:越过截止线或任一代次漂移就整份丢弃。
pub struct SealSlot {
    state: Mutex<SealSlotState>,
}

impl Default for SealSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl SealSlot {
    /// 新建空槽。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SealSlotState::default()),
        }
    }

    /// 新一轮按键出发:先把上一把取消令牌置位,再发一把新的。
    ///
    /// 返回的令牌交给排队、评分与锁外草案共享;新键到达即立刻中止旧键无用功。
    pub fn begin_request(&self) -> CancelToken {
        let mut state = self.lock();
        state.cancel.cancel();
        state.cancel = CancelToken::new();
        state.cancel.clone()
    }

    /// 主动取消当前一轮(隐私收紧、焦点切换、重连)。不封任何页。
    pub fn cancel_request(&self) {
        self.lock().cancel.cancel();
    }

    /// 当前一轮的取消令牌(只读诊断/交给后台任务)。
    pub fn current_cancel(&self) -> CancelToken {
        self.lock().cancel.clone()
    }

    /// 审计快照。
    pub fn audit(&self) -> SealAudit {
        self.lock().audit
    }

    /// 最近一次封口:(输入代次, 是否增强页, 会话实例)。
    pub fn sealed(&self) -> Option<(u64, bool, u64)> {
        self.lock()
            .sealed
            .map(|stamp| (stamp.input_gen, stamp.enhanced, stamp.incarnation))
    }

    /// 增强草案的最后一次锁内终检与换页。
    ///
    /// `clock` 在持锁后调用:截止判定用的是**锁内时刻**,不是构建草案时的
    /// 时刻。哪怕评分早按时返回,只要等锁或复核走到线外,草案就整份作废。
    pub fn seal_enhanced<T>(
        &self,
        draft: EnhancedPageDraft,
        clock: impl Fn() -> Instant,
        target: &mut T,
    ) -> SealVerdict
    where
        T: SealTarget + ?Sized,
    {
        self.seal_enhanced_inner(draft, clock, target, false).0
    }

    /// 预物化页的最后一次锁内终检与换页。
    ///
    /// 与 [`Self::seal_enhanced`] 共用同一套状态机与审计;唯一区别是换页时
    /// 走 [`SealTarget::swap_prepared`],把换下来的旧页原样交给调用方,让它在
    /// 释放槽锁之后再析构。返回的第二个值就是 [`RetiredPage`]。
    pub fn seal_prepared<T>(
        &self,
        prepared: PreparedPage,
        clock: impl Fn() -> Instant,
        target: &mut T,
    ) -> (SealVerdict, Option<RetiredPage>)
    where
        T: SealTarget + ?Sized,
    {
        let token = prepared.token();
        let choice = prepared.choice();
        // 先拆出增强页并丢掉基础页。基础页已在可见位置;这里在拿槽锁之前
        // 完成析构,不让锁外预建的大对象进入临界区。
        let (base, enhanced) = prepared.split_enhanced();
        drop(base);
        let enhanced = match choice {
            PageChoice::Enhanced => enhanced,
            PageChoice::Base => None,
        };
        match enhanced {
            Some(page) => {
                self.seal_enhanced_inner(EnhancedPageDraft::new(page), clock, target, true)
            }
            None => (self.seal_base(token, clock, target), None),
        }
    }

    fn seal_enhanced_inner<T>(
        &self,
        draft: EnhancedPageDraft,
        clock: impl Fn() -> Instant,
        target: &mut T,
        prepared: bool,
    ) -> (SealVerdict, Option<RetiredPage>)
    where
        T: SealTarget + ?Sized,
    {
        let token = draft.token();
        let generations = token.generations();
        let mut state = self.lock();
        state.audit.attempts = state.audit.attempts.saturating_add(1);
        // 同一帧只能封一次:重复尝试在锁内就被拒,草案原地丢弃。
        if state.is_sealed(&generations) {
            state.audit.rejected_duplicate = state.audit.rejected_duplicate.saturating_add(1);
            return (SealVerdict::Duplicate, None);
        }
        let now = clock();
        if token.expired_at(now) {
            // 评分按时返回,但等锁/复核越线:放弃草案,只封基础页。
            //
            // 草案不在这里 `drop`:函数参数在局部变量(槽锁 guard)之后析构,
            // 因此丢弃大草案的内存释放发生在锁外,不会拉长临界区。
            state.audit.late_after_deadline = state.audit.late_after_deadline.saturating_add(1);
            return (
                Self::seal_base_locked(
                    &mut state,
                    token,
                    now,
                    clock,
                    target,
                    SealFallback::DeadlineCrossed,
                ),
                None,
            );
        }
        let live = target.live();
        // 重连/新实例优先于同实例内的 ABA:换会话时旧序号不再有意义。
        if generations.session_id != live.session_id
            || generations.incarnation != live.incarnation
            || generations.instance != live.instance
        {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            state.audit.abandoned = state.audit.abandoned.saturating_add(1);
            return (
                SealVerdict::Abandoned(SealFallback::Drift(SealDrift::Session)),
                None,
            );
        }
        // ABA:序号/可见代只能前进。旧令牌即使七项值碰巧回到同一组,也不得
        // 重新封口;这一检查先于普通七维漂移,但晚于会话身份。
        if state.is_stale_sequence(&generations) {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            state.audit.abandoned = state.audit.abandoned.saturating_add(1);
            return (SealVerdict::Abandoned(SealFallback::StaleSequence), None);
        }
        state.observe_sequence(&generations);
        if let Some(drift) = token.drift(&live) {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            if drift.replaces_input() {
                // 新键已经拥有这一帧:基础页也不再属于当前输入。
                state.audit.abandoned = state.audit.abandoned.saturating_add(1);
                return (SealVerdict::Abandoned(SealFallback::Drift(drift)), None);
            }
            return (
                Self::seal_base_locked(
                    &mut state,
                    token,
                    now,
                    clock,
                    target,
                    SealFallback::Drift(drift),
                ),
                None,
            );
        }
        // 换页前再取一次时钟:截止判定必须在真正换页之前成立。
        let now = clock();
        if token.expired_at(now) {
            state.audit.late_after_deadline = state.audit.late_after_deadline.saturating_add(1);
            return (
                Self::seal_base_locked(
                    &mut state,
                    token,
                    now,
                    clock,
                    target,
                    SealFallback::DeadlineCrossed,
                ),
                None,
            );
        }
        let page = draft.into_page();
        let (swap, retired) = if prepared {
            target.swap_prepared(page)
        } else {
            (target.swap_enhanced(page), None)
        };
        match swap {
            SealSwap::Applied => {}
            // 本键仍有效,只是这一页不该上:同一次锁内改封基础页。
            SealSwap::Rejected => {
                state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
                return (
                    Self::seal_base_locked(
                        &mut state,
                        token,
                        now,
                        clock,
                        target,
                        SealFallback::NoDraft,
                    ),
                    retired,
                );
            }
            // 事务槽已经不是这个键的 Pending:不发布任何页。
            SealSwap::NotPending => {
                state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
                state.audit.abandoned = state.audit.abandoned.saturating_add(1);
                return (
                    SealVerdict::Abandoned(SealFallback::SlotNotPending),
                    retired,
                );
            }
        }
        state.audit.sealed_enhanced = state.audit.sealed_enhanced.saturating_add(1);
        state.sealed = Some(SealStamp {
            session_id: generations.session_id,
            incarnation: generations.incarnation,
            instance: generations.instance,
            input_gen: generations.input_gen,
            seq: generations.seq,
            visible_gen: generations.visible_gen,
            enhanced: true,
        });
        // 换页后的自检:可见页必须就是草案这一代。
        if target.visible_page() != Some((generations.input_gen, true)) {
            state.audit.stale_apply = state.audit.stale_apply.saturating_add(1);
        }
        // 换页本身也可能花时间;真的越过截止线就照实记违约,不粉饰。
        if token.expired_at(clock()) {
            state.audit.late_reorder = state.audit.late_reorder.saturating_add(1);
        }
        (SealVerdict::Enhanced, retired)
    }

    /// 没有增强草案时的基础页封口。
    pub fn seal_base<T>(
        &self,
        token: SealContextToken,
        clock: impl Fn() -> Instant,
        target: &mut T,
    ) -> SealVerdict
    where
        T: SealTarget + ?Sized,
    {
        self.seal_base_with(token, SealFallback::NoDraft, clock, target)
    }

    /// 带明确原因的基础页封口(取消、草案 panic、预算关闭等)。
    ///
    /// 原因只进匿名审计,不改变封口语义:锁内仍然核会话/输入代次、核截止线,
    /// 越线就记 `BaseOverDeadline`,绝不因为「反正只封基础页」就跳过检查。
    pub fn seal_base_with<T>(
        &self,
        token: SealContextToken,
        fallback: SealFallback,
        clock: impl Fn() -> Instant,
        target: &mut T,
    ) -> SealVerdict
    where
        T: SealTarget + ?Sized,
    {
        let generations = token.generations();
        let mut state = self.lock();
        state.audit.attempts = state.audit.attempts.saturating_add(1);
        if state.is_sealed(&generations) {
            state.audit.rejected_duplicate = state.audit.rejected_duplicate.saturating_add(1);
            return SealVerdict::Duplicate;
        }
        // 终检顺序固定为「时钟 → 七项代次」;基础页同样先取锁内时刻。
        let now = clock();
        let live = target.live();
        // 重连优先:换会话时旧序号不再参与 ABA 判定。
        if generations.session_id != live.session_id
            || generations.incarnation != live.incarnation
            || generations.instance != live.instance
        {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            state.audit.abandoned = state.audit.abandoned.saturating_add(1);
            return SealVerdict::Abandoned(SealFallback::Drift(SealDrift::Session));
        }
        // 基础页也不能被 ABA 的旧序号/旧可见代回灌。
        if state.is_stale_sequence(&generations) {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            state.audit.abandoned = state.audit.abandoned.saturating_add(1);
            return SealVerdict::Abandoned(SealFallback::StaleSequence);
        }
        state.observe_sequence(&generations);
        if let Some(drift) = token.drift(&live) {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            if drift.replaces_input() {
                state.audit.abandoned = state.audit.abandoned.saturating_add(1);
                return SealVerdict::Abandoned(SealFallback::Drift(drift));
            }
        }
        Self::seal_base_locked(&mut state, token, now, clock, target, fallback)
    }

    /// 记一次锁外草案 panic 的核对结果。
    ///
    /// 草案构建只拿 `&Engine`,结构上不可能写引擎;调用方仍在回落前比对
    /// 一次活代次,把「到底有没有半截写入」记成可审计的 0/1,而不是口头保证。
    pub fn note_draft_panic(&self, engine_intact: bool) {
        let mut state = self.lock();
        state.audit.draft_panicked = state.audit.draft_panicked.saturating_add(1);
        if !engine_intact {
            state.audit.partial_mutation_on_panic =
                state.audit.partial_mutation_on_panic.saturating_add(1);
        }
    }

    /// 锁内基础页封口:越线照实记失败指标,但仍然封上安全页。
    fn seal_base_locked<T>(
        state: &mut SealSlotState,
        token: SealContextToken,
        now: Instant,
        clock: impl Fn() -> Instant,
        target: &mut T,
        fallback: SealFallback,
    ) -> SealVerdict
    where
        T: SealTarget + ?Sized,
    {
        let generations = token.generations();
        let over_deadline = token.expired_at(now) || token.expired_at(clock());
        if !target.seal_base() {
            state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            state.audit.abandoned = state.audit.abandoned.saturating_add(1);
            return SealVerdict::Abandoned(SealFallback::SlotNotPending);
        }
        state.audit.sealed_base = state.audit.sealed_base.saturating_add(1);
        state.sealed = Some(SealStamp {
            session_id: generations.session_id,
            incarnation: generations.incarnation,
            instance: generations.instance,
            input_gen: generations.input_gen,
            seq: generations.seq,
            visible_gen: generations.visible_gen,
            enhanced: false,
        });
        if over_deadline {
            state.audit.base_over_deadline = state.audit.base_over_deadline.saturating_add(1);
            SealVerdict::BaseOverDeadline(fallback)
        } else {
            SealVerdict::Base(fallback)
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SealSlotState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl SealSlotState {
    fn is_sealed(&self, live: &SealGenerations) -> bool {
        self.sealed.is_some_and(|stamp| {
            stamp.session_id == live.session_id
                && stamp.incarnation == live.incarnation
                && stamp.instance == live.instance
                && stamp.input_gen == live.input_gen
                && stamp.seq == live.seq
                && stamp.visible_gen == live.visible_gen
        })
    }

    /// 序号只能前进;可见代只能前进。旧路径的 0 表示未携带,不做限制。
    fn is_stale_sequence(&self, live: &SealGenerations) -> bool {
        (live.seq != 0 && live.seq <= self.last_seq)
            || (live.visible_gen != 0 && live.visible_gen <= self.last_visible_gen)
    }

    fn observe_sequence(&mut self, live: &SealGenerations) {
        self.last_seq = self.last_seq.max(live.seq);
        self.last_visible_gen = self.last_visible_gen.max(live.visible_gen);
    }
}

impl InputFrame {
    /// 从一次音节图分析建立输入证据。音节图由调用方持有并交给解码复用。
    pub(crate) fn analyze(lattice: &Lattice, input: FrameInput<'_>) -> Self {
        let signals = InputSignals {
            complete_full_pinyin: lattice.complete,
            single_full_syllable: lattice.single_syllable,
            full_pinyin_paths: lattice.full_path_count,
            has_abbreviation_path: lattice.has_abbreviation_path(input.query),
            quick_trigger: input.quick_trigger,
            auxiliary_active: input.raw.contains('`') || input.query.contains('`'),
            ..InputSignals::default()
        };
        let canonical_bounds = lattice.literal_bounds.clone();
        Self {
            raw: input.raw.to_string(),
            query: input.query.to_string(),
            scheme_id: input.scheme.to_string(),
            raw_at: input.raw_at.to_vec(),
            canonical_bounds,
            signals,
            context: input.context.clone(),
            revision: input.revision,
            raw_to_query: input.raw_to_query.to_vec(),
            seal: None,
            policy_epoch: PolicyEpochCell::default(),
        }
    }

    /// 形码等不吃音节的方案的输入帧:没有拼音分析,原始串原样作为查询串。
    pub(crate) fn opaque(
        raw: &str,
        scheme: &str,
        context: &SurroundingContext,
        revision: PoolRevision,
    ) -> Self {
        let mut literal_bounds = vec![false; raw.len() + 1];
        if let Some(last) = literal_bounds.last_mut() {
            *last = true;
        }
        Self {
            raw: raw.to_string(),
            query: raw.to_string(),
            scheme_id: scheme.to_string(),
            raw_at: (0..=raw.len()).collect(),
            canonical_bounds: literal_bounds,
            signals: InputSignals::default(),
            context: context.clone(),
            revision,
            raw_to_query: (0..=raw.len()).collect(),
            seal: None,
            policy_epoch: PolicyEpochCell::default(),
        }
    }

    /// 带封口身份的副本;物化页在锁外预建,落位时只移动。
    pub(crate) fn with_seal(mut self, seal: PageSealStamp) -> Self {
        self.seal = Some(seal);
        self
    }

    /// 最近一次落位页的令牌与类型。
    pub fn seal_stamp(&self) -> Option<PageSealStamp> {
        self.seal
    }

    /// 当前策略快照对应的单调代。
    pub fn policy_generation(&self, current: &SealPolicy) -> u64 {
        self.policy_epoch.generation(*current)
    }

    /// 新帧继承上一帧的策略代;没有上一帧时从 0 开始。
    pub(crate) fn inherit_policy_epoch(&mut self, previous: Option<&Self>) {
        self.policy_epoch.inherit(previous);
    }

    /// 原始击键边界 → 查询串边界。
    pub(crate) fn raw_to_query(&self) -> &[usize] {
        &self.raw_to_query
    }

    /// 从当前候选池补齐词典与英文命中信号。
    ///
    /// 只读候选池,不改任何候选。`no_learn`、`trusted`、`personal` 都不参与这里的
    /// 判断;只看召回来源、读法类型与词典证据。
    pub fn observe_pool(&mut self, pool: &CandidatePool) {
        let mut exact_count = 0u16;
        let mut best_exact_freq = 0u64;
        let mut literal_hit = false;
        let mut backed = false;
        let mut english_exact = false;
        let mut english_prefix = false;
        for candidate in pool.iter() {
            if candidate.source.is_english() || candidate.language == Language::English {
                match candidate.reading.kind {
                    ReadingKind::EnglishExact => english_exact = true,
                    ReadingKind::EnglishPrefix => english_prefix = true,
                    _ => {}
                }
                continue;
            }
            if !matches!(
                candidate.source,
                Source::Dictionary
                    | Source::Composition
                    | Source::UserWord
                    | Source::RawMemory
                    | Source::RecentPick
                    | Source::Prediction
            ) {
                continue;
            }
            if candidate.reading.exact && candidate.dictionary.trusted_reading {
                exact_count = exact_count.saturating_add(1);
                best_exact_freq = best_exact_freq.max(candidate.dictionary.freq);
            }
            backed |= candidate.dictionary.lexical_backed;
            literal_hit |= matches!(
                candidate.reading.kind,
                ReadingKind::FullPinyin | ReadingKind::Abbreviation | ReadingKind::MixedPinyin
            ) && candidate.reading.edits == 0
                && !candidate.learning.correction
                && !candidate.learning.completion
                && candidate.dictionary.freq > 0;
        }
        self.signals.exact_chinese_count = exact_count;
        self.signals.best_exact_chinese_freq = best_exact_freq;
        self.signals.has_literal_chinese_hit = literal_hit;
        self.signals.has_backed_chinese_word = backed;
        self.signals.has_english_exact = english_exact;
        self.signals.has_english_prefix = english_prefix;
    }
}
