//! 候选证据:词典事实、个人事实与神经模型评分分开保存。
//!
//! 蓝图 5.3/5.4 的核心约束是一条切分上的个人加分不能证明用户确认过整句。
//! 因此个人证据显式区分「整词/整句明确学习」与「子词、词序、原串记忆、近期选择」
//! 这些局部收益,并提供 [`PersonalEvidence::has_whole_confirmation`] 作为唯一
//! 的整句确认判断。词典证据同理只描述词条与读法,不承担保护或模型准入语义。
//!
//! 5B.1 的神经评分协议也在这里定义:rerank 负责推理,ranking 只保存纯数据与
//! 校验规则。可缺失的分项一律用 `Option`,禁止用 `0.0` 代表「未评分」或
//! 「推理失败」;短期 `neural_memory_gain` 属于个人证据,不进入 [`ModelEvidence`]。

use std::collections::HashSet;

use crate::calibration::Calibrator;
use crate::candidate::{CandidateId, CandidatePool, PoolRevision};
use crate::context::{EditIntent, SurroundingContext};

/// 单 token 对数概率证据的饱和界(规格 5B.2)。
///
/// 左文主体分与右文续写增益都以「每 token 平均对数概率」为单位,共用这一把
/// 尺子:右文续写按规格 clamp 到 ±4,左文主体分在确定性回退里也用同一个界,
/// 不另造没有依据的权重。它不是可调超参,而是「一个 token 的证据最多算多少」
/// 的规格常量。
pub const PER_TOKEN_GAIN_CLAMP: f64 = 4.0;

/// 词典证据。全部来自词条或词图,不含任何用户行为。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DictionaryEvidence {
    /// 整条读法逐音节命中词典(含简拼),没有模糊扩写或手误纠正。
    /// 旧 `Candidate.trusted` 只到这个含义,不是「可以免于模型评分」。
    pub trusted_reading: bool,
    /// 词典词频;用户独有词为 0。
    pub freq: u64,
    /// 两个及以上精确词典词拼成的整句(没有单条词频)。
    pub sentence: bool,
    /// 整条读法有词典依据:单条整词,或每个内部边界都有搭配表证明。
    /// 旧 `Candidate.lexical_evidence`。
    pub lexical_backed: bool,
    /// 与刚上屏的词在词典里接成整词。只描述语言事实,不改写排序。
    pub attested_context: bool,
}

/// 条件语言模型对一条路径的累计分项。
///
/// 只描述模型给分的来源,不含用户行为,也不额外计入任何总分:
/// 候选记录的 `legacy_score` 已经包含这些分项,
/// 诊断层只做归因。字段与解码器的路径增益一一对应,默认值全为 0。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LanguageEvidence {
    /// 词内字符对数增益(已跨词累加)。
    pub char_score: f64,
    /// 节点自带的词面先验(总分里的扣分项)。
    pub lexical: f64,
    /// 词级增益合计(左搭配、词对、虚拟增量与完整覆盖修正加权后)。
    pub word_gain: f64,
    /// LYCL 左搭配(尾后缀 × 词)的最大分。
    pub left_gram: f64,
    /// LYCM 词对增益。
    pub word_pair: f64,
    /// LYCM 词对内部结构增量(虚拟增量)。
    pub virtual_delta: f64,
    /// 两段完整覆盖修正。
    pub full_cover: f64,
    /// 右边界合计(`right_word + right_char`)。
    pub boundary: f64,
    /// 候选尾词与右侧开头词的搭配分。
    pub right_word: f64,
    /// 右文首字符的边界分(句末或续接)。
    pub right_char: f64,
    /// 右文是句末/空串时的句末概率本身;续接与无右文为 0。
    pub end_of_clause: f64,
}

/// 个人证据。每一项只回答一个问题,不互相推导。
///
/// 5C(T13)把一个候选的个人分拆成真实分量,口径固定为:
///
/// * [`Self::component_gain`]、[`Self::transition_gain`]、[`Self::raw_memory_gain`]
///   与 [`Self::recent_pick_gain`] 是**已计分分量**,已经包含在候选的排序分里;
/// * [`Self::whole_uses`]、[`Self::whole_confirmations`] 是计数,不是加分;
///   旧 `UserDict` 档案没有显式整句确认事件,其 `whole_confirmations` 为 0;
/// * [`Self::constructed_phrase_gain`]、[`Self::english_confirmation_gain`]、
///   [`Self::mixed_confirmation_gain`] 与 [`Self::neural_memory_gain`] 是**未计分**
///   的原始证据,留给 T14/T15,本阶段绝不进入有效总分;
/// * [`Self::index_memory_gain`] 是只读记忆索引的融合证据,[`Self::domain_gain`]
///   只是其中分域独有的补充部分,**已经包含在 `index_memory_gain` 里**,两者都
///   不得再次加入总分。
///
/// [`Self::legacy_gain`] 与结构化分量互斥,由 [`Self::structured_assembled`]
/// 决定哪一边是权威值:旧适配层只填 `legacy_gain`,新装配器只填分量并把
/// `legacy_gain` 保持为 0。两者相加就是重复计分,见
/// [`Self::effective_personal_total`]。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PersonalEvidence {
    /// 当前按键下用户对该词的有效层级(保持率加权的使用次数)。
    pub whole_level: f64,
    /// 用户明确选择过该整词的次数。旧用户词库的真实使用次数直接透传;
    /// 它只说明词被选过,不证明整句被确认过。
    pub whole_uses: u32,
    /// 用户明确确认过完整句子的次数。只有这个计数能证明整句被选择过。
    /// 旧 `UserDict` 档案没有这个计数,历史数据按 0 处理;普通学习路径的子词
    /// 加分也不会写到这里,只有只读索引里的显式整句确认事件才计数。
    pub whole_confirmations: u32,

    /// 造句/短语记忆的独立加分。T13 还没有独立来源,保持 0。
    pub constructed_phrase_gain: f64,
    /// 路径上已学习子词的饱和加分。普通解码路径里的个人分只到这里,
    /// 绝不伪装成整句确认。
    pub component_gain: f64,
    /// 路径上个人词序习惯的加分。
    pub transition_gain: f64,
    /// 原样输入记忆(同一击键串上屏过的词)的加分。
    pub raw_memory_gain: f64,
    /// 近期选择带来的加分。
    pub recent_pick_gain: f64,
    /// 英文确认记忆的原始分。只做证据,本阶段不进入排序总分。
    pub english_confirmation_gain: f64,
    /// 中英文混合表达确认的原始分。T13 还没有独立来源,保持 0。
    pub mixed_confirmation_gain: f64,
    /// 该候选是当前输入键下的近期选择。发布器的首页保留偏好只读这个标记;
    /// 它不证明用户确认过整句(见 [`Self::has_whole_confirmation`])。
    pub recent_pick: bool,

    /// 用户刚误选过该词的惩罚;`> 0` 时不许占首位。旧字段是布尔,适配为 0/1。
    pub explicit_rejection: f32,
    /// 用户明确置顶该词。发布位置另见 [`crate::policy::Placement`]。
    pub pinned: bool,

    /// 模糊组学习减价(旧 `Candidate.relief`,已包含在解码分数里)。
    pub fuzzy_relief: f64,

    /// 只读记忆索引给出的融合个人证据(全局 + 分域已去重)。
    ///
    /// 只在 `MemoryView::expose_new_memory() && access().can_expose` 时装配;
    /// 它是影子证据,**不进入 [`Self::effective_personal_total`]**,也不改变
    /// 任何候选顺序、分数或上屏语义。T17 的分级启用只读取下面的阶段字段,
    /// 不读取这个聚合值,避免同一份证据被算第二次。
    pub index_memory_gain: f64,
    /// T17 第一阶：词级长期记忆的未计分原始收益(词条 + 原串记忆)。
    ///
    /// 只是原始证据,不进入 [`Self::effective_personal_total`];是否生效、
    /// 以多少权重生效由 [`lueying_ranking::LongTermMemoryRollout`] 决定。
    pub long_term_word_gain: f64,
    /// T17 第二阶：词序长期记忆的未计分原始收益。
    ///
    /// 与 [`Self::long_term_word_gain`] 分开保存,分级开关才能只启用其中一阶。
    pub long_term_transition_gain: f64,
    /// 分域快照独有的补充增益,是 `index_memory_gain` 的子集。
    /// 与全局重复的同一事实已经被融合成最大值,这里只记补充部分,
    /// 绝不重复加入总分。
    pub domain_gain: f64,
    /// 短期神经记忆增益。T15 才接入,本阶段保持 0。
    pub neural_memory_gain: f64,

    /// 结构化装配标记,决定总分取哪一边:
    ///
    /// * `false`:旧适配层,[`Self::legacy_gain`] 是唯一权威总分,分量恒为 0;
    /// * `true`:新装配器,四个计分分量是权威值,`legacy_gain` 必须为 0。
    pub structured_assembled: bool,

    /// 旧解码器累加后的个人总分(旧 `Candidate.personal`)。
    ///
    /// 旧链路在构造时就合并了子词、词序与原串记忆的加分,事后无法拆分;适配层
    /// 整体放在这里,分量字段留 0。结构化装配时本字段必须保持 0,避免同一笔
    /// 加分被算两次。
    pub legacy_gain: f64,
}

impl PersonalEvidence {
    /// 用户是否明确确认过完整句子。
    ///
    /// 句中包含个人常用词、单字获得个人加分、词与词之间有个人搭配、路径上个人
    /// 加分总和为正、句子里有被置顶过的子词——这些都不能让本方法返回真。
    pub fn has_whole_confirmation(&self) -> bool {
        self.whole_confirmations > 0
    }

    /// 当前可用的个人加分总额,互斥契约的唯一入口。
    ///
    /// 只要已装配结构化分量(任一分量非 0,或显式标了
    /// [`Self::structured_assembled`]),就只累加四个已计分分量,**不再叠加
    /// `legacy_gain`**;否则只取 `legacy_gain`,结构化分量一律不参与。
    ///
    /// 索引影子证据(`index_memory_gain` / `domain_gain` / 整句确认 / 未计分
    /// 原始分)永远不在这里,避免同一份证据被算第二次。
    pub fn effective_personal_total(&self) -> f64 {
        if self.structured_assembled || self.has_scored_components() {
            self.component_gain
                + self.transition_gain
                + self.raw_memory_gain
                + self.recent_pick_gain
        } else {
            self.legacy_gain
        }
    }

    /// 是否已写入任一已计分分量。
    pub fn has_scored_components(&self) -> bool {
        self.component_gain != 0.0
            || self.transition_gain != 0.0
            || self.raw_memory_gain != 0.0
            || self.recent_pick_gain != 0.0
    }

    /// [`Self::effective_personal_total`] 的兼容别名。
    pub fn gain(&self) -> f64 {
        self.effective_personal_total()
    }

    /// 是否有任何个人证据在起作用(只作为排序特征,不决定模型是否运行)。
    pub fn has_gain(&self) -> bool {
        self.gain() > 0.0 || self.fuzzy_relief > 0.0
    }

    /// 是否被用户明确误选惩罚标记。
    pub fn is_rejected(&self) -> bool {
        self.explicit_rejection > 0.0
    }
}

/// 一次评分请求所属的轻量帧身份。
///
/// 只放回答「这份评分是否还属于当前帧」所需的字段:候选池版本、引擎版本、
/// 隐私代次与会话化身份。评分返回时必须逐项对照,晚到的旧帧直接拒绝。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct FrameIdentity {
    /// 评分时看到的候选池版本。
    pub pool_revision: PoolRevision,
    /// 输入引擎/模型装配版本。
    pub engine_revision: u64,
    /// 隐私代次;用户清理或切换私密状态时递增。
    pub privacy_generation: u64,
    /// 会话化身份;同一宿主进程内区分不同输入会话。
    pub session_incarnation: u64,
}

impl FrameIdentity {
    pub const fn new(
        pool_revision: PoolRevision,
        engine_revision: u64,
        privacy_generation: u64,
        session_incarnation: u64,
    ) -> Self {
        Self {
            pool_revision,
            engine_revision,
            privacy_generation,
            session_incarnation,
        }
    }
}

/// 模型自身声明支持的评分能力。
///
/// 只描述模型能算什么,不描述本帧允许算什么(那是 [`ScoreBudget`])。
/// T08 的左文主体分不读这些位,这里先为 Phase 6/8 的意图与双向分预留。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct ModelCapabilities {
    /// 能条件化右文。
    pub supports_right_context: bool,
    /// 能给出左右双向联合判断。
    pub supports_bidirectional: bool,
    /// 能给出输入意图分布。
    pub supports_intent: bool,
}

/// 一次评分可用的预算。
///
/// 超出候选数或 Trie 节点数时按顺序截断,并标记
/// [`CompletionStatus::PartialBudget`]。右文单独有候选数与 token 数上限:规格
/// 5B.2 要求首版只给高竞争候选追加短右文,禁止对整池候选无条件续写。`None`
/// 表示「没特别指定」,推理层取自己的默认上限;`Some(0)` 才是明确关闭。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ScoreBudget {
    /// 最多评分多少条候选。
    pub max_candidates: usize,
    /// 最多展开多少个 Trie 节点(去重后的字符前缀)。
    pub max_trie_nodes: usize,
    /// 剩余时间预算(微秒);`0` 表示本帧没有时间上限。
    pub remaining_us: u32,
    /// 本帧允许条件化右文。
    pub allow_right_context: bool,
    /// 最多给多少条候选追加右文;`None` 取推理层默认上限(仍是有界值)。
    pub max_right_candidates: Option<usize>,
    /// 最多续写多少个右文字符;`None` 取推理层默认上限。
    pub max_right_tokens: Option<usize>,
}

impl ScoreBudget {
    /// 不设候选/Trie 上限的预算。右文默认关闭;开启后仍受推理层的有界默认上限。
    pub const UNLIMITED: Self = Self {
        max_candidates: usize::MAX,
        max_trie_nodes: usize::MAX,
        remaining_us: 0,
        allow_right_context: false,
        max_right_candidates: None,
        max_right_tokens: None,
    };
}

impl Default for ScoreBudget {
    fn default() -> Self {
        Self::UNLIMITED
    }
}

/// 交给模型的只读候选特征。
///
/// 只保留「模型能看到什么」,不含名次、准入或学习结果。`is_trusted` 与
/// `is_locked` 是门控事实,不是放弃整批评分的理由:模型仍然要给出主体分,
/// 由准入层决定是否采用。
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreCandidate {
    /// 当前池版本内的稳定序号。
    pub id: CandidateId,
    /// 候选文本。
    pub text: String,
    /// 词典/整词证据可信。
    pub is_trusted: bool,
    /// 被锁定或置顶。
    pub is_locked: bool,
}

impl ScoreCandidate {
    pub fn new(id: CandidateId, text: impl Into<String>) -> Self {
        Self {
            id,
            text: text.into(),
            is_trusted: false,
            is_locked: false,
        }
    }

    /// 标记为可信整词。
    pub fn trusted(mut self) -> Self {
        self.is_trusted = true;
        self
    }

    /// 标记为锁定/置顶。
    pub fn locked(mut self) -> Self {
        self.is_locked = true;
        self
    }
}

/// 一次纯评分请求。
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreRequest {
    /// 本帧身份。
    pub frame_identity: FrameIdentity,
    /// 光标两侧正文;T08 只读左文。
    pub context: SurroundingContext,
    /// 候选的只读特征,顺序即调用方顺序。
    pub candidates: Vec<ScoreCandidate>,
    /// 模型能力声明。
    pub capabilities: ModelCapabilities,
    /// 本帧预算。
    pub budget: ScoreBudget,
    /// 本次编辑的意图(规格 5.8)。默认 [`EditIntent::Continuation`]。
    pub edit_intent: EditIntent,
    /// 原始击键串(规格 5.8 的 `[INPUT]` 段)。空串表示调用方没给。
    pub input_raw: String,
}

impl ScoreRequest {
    pub fn new(
        frame_identity: FrameIdentity,
        context: SurroundingContext,
        candidates: Vec<ScoreCandidate>,
    ) -> Self {
        Self {
            frame_identity,
            context,
            candidates,
            capabilities: ModelCapabilities::default(),
            budget: ScoreBudget::default(),
            edit_intent: EditIntent::Continuation,
            input_raw: String::new(),
        }
    }

    /// 指定编辑意图。
    pub fn with_edit_intent(mut self, intent: EditIntent) -> Self {
        self.edit_intent = intent;
        self
    }

    /// 指定原始击键串。
    pub fn with_input_raw(mut self, input_raw: impl Into<String>) -> Self {
        self.input_raw = input_raw.into();
        self
    }

    /// 指定本帧预算。
    pub fn with_budget(mut self, budget: ScoreBudget) -> Self {
        self.budget = budget;
        self
    }
}

/// 一条候选的纯模型证据。
///
/// 每一项独立可缺失:没有算出来就是 `None`,绝不用 `0.0` 伪装。左文主体分填
/// `candidate_logp_sum`、`candidate_tokens` 与 `known_ratio`;右文续写填
/// `right_logp_sum`、`right_baseline_logp_sum` 与 `right_tokens`。未知右文与
/// 已知空右文都不产生右文特征,两者都保持 `None` / `0`。
///
/// Phase 8 的双向/填空模型只填 `bidirectional_logit`、`intent_logits` 与
/// `confidence`,并把 `candidate_logp_sum` / `right_logp_sum` 保持为 `None`:
/// 双向判别分经过**独立校准器**([`ModelEvidence::bidirectional_probability`]),
/// 绝不冒充 AR 对数概率。短期 `neural_memory_gain` 不在这里。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelEvidence {
    /// 候选主体在左文条件下的累计对数概率。
    pub candidate_logp_sum: Option<f64>,
    /// 主体实际评分的 token 数。
    pub candidate_tokens: u32,
    /// 右文续写的累计对数概率 `log P(R_{1:k} | L, C)`。
    pub right_logp_sum: Option<f64>,
    /// 同一右文在无候选条件下的基线累计对数概率 `log P(R_{1:k} | L)`。
    pub right_baseline_logp_sum: Option<f64>,
    /// 右文实际评分的 token 数(`k`)。
    pub right_tokens: u32,
    /// 模型认识的字占候选总字数的比例。
    ///
    /// 这是**当前证据来源模型**的覆盖率。AR 与双向模型各自填自己的值;
    /// 合并证据时不得把双向覆盖率写回这里,否则纯双向训练视图与线上
    /// 纯双向推理会出现 `known_ratio` 来源漂移。
    pub known_ratio: f32,
    /// 双向模型自己的词表覆盖率;只有双向证据存在时才是 `Some`。
    ///
    /// 与 [`Self::known_ratio`] 严格独立:合并 AR 与双向证据时只写这个字段,
    /// 不覆盖 AR 侧覆盖率。
    pub bidirectional_known_ratio: Option<f32>,
    /// 双向联合判别 logit。与 AR 对数概率不同量纲,必须经**双向专用**
    /// 校准器解释;不得写进 `candidate_logp_sum`。
    pub bidirectional_logit: Option<f64>,
    /// 意图四分类 logits,顺序固定为
    /// `[续写, 插入, 选区替换, 局部补全]`([`EditIntent::index`])。
    pub intent_logits: Option<[f32; 4]>,
    /// 模型自报置信度。AR 模型暂不产生;双向模型填自身概率。
    pub confidence: Option<f32>,
}

impl ModelEvidence {
    /// 没有评分:保留真实的 `known_ratio`,但所有分项为空。
    pub fn unscored(known_ratio: f32) -> Self {
        Self {
            known_ratio,
            ..Self::default()
        }
    }

    /// 只填左文主体分。
    pub fn left_context(candidate_logp_sum: f32, candidate_tokens: u32, known_ratio: f32) -> Self {
        Self {
            candidate_logp_sum: Some(f64::from(candidate_logp_sum)),
            candidate_tokens,
            known_ratio,
            ..Self::default()
        }
    }

    /// 是否真的得到了候选主体分。
    pub fn is_scored(&self) -> bool {
        self.candidate_logp_sum.is_some()
    }

    /// 填入右文续写分项。
    ///
    /// 只有真实续写过(`tokens > 0`)且两个累计对数概率都有限时才写入;否则保持
    /// `None` / `0`,不把「没算出来」写成 0.0。[`ScoreBatch::validate`] 要求
    /// `right_tokens > 0` 必须有 `right_logp_sum`,基线也必须有续写分,本方法
    /// 三项一起写,因此不会产出被拒绝的组合。
    pub fn with_right_continuation(
        mut self,
        right_logp_sum: f64,
        right_baseline_logp_sum: f64,
        right_tokens: u32,
    ) -> Self {
        if right_tokens > 0 && right_logp_sum.is_finite() && right_baseline_logp_sum.is_finite() {
            self.right_logp_sum = Some(right_logp_sum);
            self.right_baseline_logp_sum = Some(right_baseline_logp_sum);
            self.right_tokens = right_tokens;
        }
        self
    }

    /// 右文续接增益 `G_R`,规格 5B.2:
    ///
    /// ```text
    /// clamp((log P(R_{1:k}|L,C) - log P(R_{1:k}|L)) / max(1, k), -4, 4)
    /// ```
    ///
    /// 只有两个累计对数概率都存在且 `right_tokens > 0` 时才有值;右文缺失时
    /// 返回 `None`,绝不退化成 0.0 的「中性」收益。
    pub fn right_continuation_gain(&self) -> Option<f64> {
        let (Some(right), Some(baseline)) = (self.right_logp_sum, self.right_baseline_logp_sum)
        else {
            return None;
        };
        if self.right_tokens == 0 {
            return None;
        }
        let gain = (right - baseline) / f64::from(self.right_tokens);
        Some(gain.clamp(-PER_TOKEN_GAIN_CLAMP, PER_TOKEN_GAIN_CLAMP))
    }

    /// 独立校准后的双向判别概率。
    ///
    /// `bidirectional_logit` **不是** AR 的候选对数概率,不能用 AR 的
    /// [`Calibrator`] 解释,也不能冒充 `candidate_logp_sum`。这里只接受调用方
    /// 传入的**双向专用**校准器;没有双向 logit 时返回 `None`。
    pub fn bidirectional_probability(&self, calibrator: &Calibrator) -> Option<f32> {
        let logit = self.bidirectional_logit.filter(|value| value.is_finite())?;
        Some(calibrator.calibrate_logit(logit))
    }

    /// 双向判别增益 `G_B`:独立校准后的概率映射为有界、单调、居中于 0 的分数。
    ///
    /// 口径是「对数几率」:
    ///
    /// ```text
    /// clamp(ln(p / (1 - p)), -4, 4)
    /// ```
    ///
    /// 它与左/右文 AR 尺子同为「每 token 自然对数」量级,共用
    /// [`PER_TOKEN_GAIN_CLAMP`],但来源完全独立:概率来自双向专用校准器,
    /// 计算路径不经过 `candidate_logp_sum`,也不会回写它。`p = 0.5` 恰为 0,
    /// 越小越负、越大越正;极端概率只钳位到 ±4,不产生无穷大。
    ///
    /// 没有双向 logit 时返回 `None`,绝不退化成 0.0 的「中性」收益。
    pub fn bidirectional_gain(&self, calibrator: &Calibrator) -> Option<f64> {
        let probability = f64::from(self.bidirectional_probability(calibrator)?);
        if !probability.is_finite() {
            return None;
        }
        let odds = if probability <= 0.0 {
            f64::NEG_INFINITY
        } else if probability >= 1.0 {
            f64::INFINITY
        } else {
            (probability / (1.0 - probability)).ln()
        };
        let gain = odds.clamp(-PER_TOKEN_GAIN_CLAMP, PER_TOKEN_GAIN_CLAMP);
        gain.is_finite().then_some(gain)
    }

    /// 意图四分类 logits 的稳定 softmax。
    ///
    /// 先减最大值再取指数,避免 `exp` 溢出;任一 logit 非有限时返回 `None`,
    /// 不用一个假分布掩盖坏数据。结果四项之和为 1(浮点误差内)。
    pub fn intent_distribution(&self) -> Option<[f32; 4]> {
        let logits = self.intent_logits?;
        if logits.iter().any(|value| !value.is_finite()) {
            return None;
        }
        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut probabilities = [0f32; 4];
        let mut sum = 0f32;
        for (probability, logit) in probabilities.iter_mut().zip(logits) {
            let value = (logit - max).exp();
            *probability = value;
            sum += value;
        }
        if !sum.is_finite() || sum <= 0.0 {
            return None;
        }
        for probability in &mut probabilities {
            *probability /= sum;
            if !probability.is_finite() {
                return None;
            }
        }
        Some(probabilities)
    }

    /// 每 token 平均对数概率;未评分或 token 数为 0 时为空。
    pub fn candidate_mean_logp(&self) -> Option<f64> {
        self.candidate_logp_sum
            .filter(|_| self.candidate_tokens > 0)
            .map(|sum| sum / f64::from(self.candidate_tokens))
    }

    /// 是否存在任何模型产物。用于拒绝「模型版本为 0 却带回评分」。
    pub fn has_model_outputs(&self) -> bool {
        self.candidate_logp_sum.is_some()
            || self.candidate_tokens > 0
            || self.right_logp_sum.is_some()
            || self.right_baseline_logp_sum.is_some()
            || self.right_tokens > 0
            || self.bidirectional_logit.is_some()
            || self.intent_logits.is_some()
            || self.confidence.is_some()
    }

    fn validate(&self, candidate: CandidateId) -> Result<(), ScoreBatchError> {
        for (field, value) in [
            (ScoreField::CandidateLogpSum, self.candidate_logp_sum),
            (ScoreField::RightLogpSum, self.right_logp_sum),
            (
                ScoreField::RightBaselineLogpSum,
                self.right_baseline_logp_sum,
            ),
            (ScoreField::BidirectionalLogit, self.bidirectional_logit),
        ] {
            if value.is_some_and(|value| !value.is_finite()) {
                return Err(ScoreBatchError::NonFiniteValue { candidate, field });
            }
        }
        if self
            .intent_logits
            .is_some_and(|logits| logits.iter().any(|value| !value.is_finite()))
        {
            return Err(ScoreBatchError::NonFiniteValue {
                candidate,
                field: ScoreField::IntentLogits,
            });
        }
        if self
            .confidence
            .is_some_and(|confidence| !confidence.is_finite())
        {
            return Err(ScoreBatchError::NonFiniteValue {
                candidate,
                field: ScoreField::Confidence,
            });
        }
        if !self.known_ratio.is_finite() || !(0.0..=1.0).contains(&self.known_ratio) {
            return Err(ScoreBatchError::InvalidKnownRatio {
                candidate,
                value: self.known_ratio,
            });
        }
        if let Some(value) = self.bidirectional_known_ratio
            && (!value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(ScoreBatchError::InvalidBidirectionalKnownRatio { candidate, value });
        }
        match (self.candidate_logp_sum, self.candidate_tokens) {
            (Some(_), 0) => return Err(ScoreBatchError::ScoreWithoutTokens { candidate }),
            (None, tokens) if tokens > 0 => {
                return Err(ScoreBatchError::TokensWithoutScore { candidate });
            }
            _ => {}
        }
        if self.right_tokens > 0 && self.right_logp_sum.is_none() {
            return Err(ScoreBatchError::RightTokensWithoutScore { candidate });
        }
        if self.right_baseline_logp_sum.is_some() && self.right_logp_sum.is_none() {
            return Err(ScoreBatchError::RightBaselineWithoutScore { candidate });
        }
        Ok(())
    }
}

/// 一批评分完成了多少。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum CompletionStatus {
    /// 预算内全部完成。
    Complete,
    /// 预算截断;返回的条目仍然有效。
    PartialBudget,
    /// 时间预算耗尽。
    TimedOut,
    /// 本帧未调用模型。
    #[default]
    Skipped,
    /// 模型不可用。
    Unavailable,
}

/// 一次评分返回的纯数据。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScoreBatch {
    /// 请求帧身份原样带回。
    pub frame_identity: FrameIdentity,
    /// 产出这些分数的模型版本;`0` 表示没有有效模型。
    pub model_revision: u64,
    /// 每条候选的模型证据,顺序与请求一致。
    pub scores: Vec<(CandidateId, ModelEvidence)>,
    /// 完成程度。
    pub completion_status: CompletionStatus,
}

impl ScoreBatch {
    /// 按 ID 取证据。
    pub fn get(&self, id: CandidateId) -> Option<&ModelEvidence> {
        self.scores
            .iter()
            .find(|(candidate, _)| *candidate == id)
            .map(|(_, evidence)| evidence)
    }

    /// 是否在预算内完整评分。
    pub fn is_complete(&self) -> bool {
        matches!(self.completion_status, CompletionStatus::Complete)
    }

    /// 严格校验一批评分是否属于当前帧与当前候选池。
    ///
    /// 拒绝:帧身份/池版本/隐私代次不符、ID 不属于池、重复 ID、非有限浮点、
    /// `known_ratio` 越界、分数与 token 数矛盾,以及模型版本为 0 却带回模型产物。
    pub fn validate(
        &self,
        expected: &FrameIdentity,
        pool: &CandidatePool,
    ) -> Result<(), ScoreBatchError> {
        if self.frame_identity.pool_revision != expected.pool_revision {
            return Err(ScoreBatchError::PoolRevisionMismatch {
                expected: expected.pool_revision,
                actual: self.frame_identity.pool_revision,
            });
        }
        if self.frame_identity.privacy_generation != expected.privacy_generation {
            return Err(ScoreBatchError::PrivacyGenerationMismatch {
                expected: expected.privacy_generation,
                actual: self.frame_identity.privacy_generation,
            });
        }
        if self.frame_identity != *expected {
            return Err(ScoreBatchError::FrameMismatch {
                expected: *expected,
                actual: self.frame_identity,
            });
        }
        if pool.revision() != expected.pool_revision {
            return Err(ScoreBatchError::PoolOutOfSync {
                frame: expected.pool_revision,
                pool: pool.revision(),
            });
        }

        let mut seen = HashSet::with_capacity(self.scores.len());
        let mut model_outputs = false;
        for (id, evidence) in &self.scores {
            if !seen.insert(*id) {
                return Err(ScoreBatchError::DuplicateCandidate(*id));
            }
            if pool.get(*id).is_none() {
                return Err(ScoreBatchError::UnknownCandidate(*id));
            }
            evidence.validate(*id)?;
            model_outputs |= evidence.has_model_outputs();
        }
        if self.model_revision == 0 && model_outputs {
            return Err(ScoreBatchError::MissingModelRevision);
        }
        Ok(())
    }
}

/// [`ModelEvidence`] 里被判定为非有限的字段。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ScoreField {
    CandidateLogpSum,
    RightLogpSum,
    RightBaselineLogpSum,
    BidirectionalLogit,
    IntentLogits,
    Confidence,
}

impl std::fmt::Display for ScoreField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::CandidateLogpSum => "candidate_logp_sum",
            Self::RightLogpSum => "right_logp_sum",
            Self::RightBaselineLogpSum => "right_baseline_logp_sum",
            Self::BidirectionalLogit => "bidirectional_logit",
            Self::IntentLogits => "intent_logits",
            Self::Confidence => "confidence",
        };
        formatter.write_str(name)
    }
}

/// 一批评分没有通过帧/池校验的原因。
#[derive(Clone, Debug, PartialEq)]
pub enum ScoreBatchError {
    /// 评分的池版本与当前帧不同。
    PoolRevisionMismatch {
        expected: PoolRevision,
        actual: PoolRevision,
    },
    /// 评分的隐私代次与当前帧不同。
    PrivacyGenerationMismatch { expected: u64, actual: u64 },
    /// 引擎版本或会话身份不同。
    FrameMismatch {
        expected: FrameIdentity,
        actual: FrameIdentity,
    },
    /// 传入的候选池本身与帧的池版本不同步。
    PoolOutOfSync {
        frame: PoolRevision,
        pool: PoolRevision,
    },
    /// 返回了不属于当前池的候选 ID。
    UnknownCandidate(CandidateId),
    /// 同一候选出现多次。
    DuplicateCandidate(CandidateId),
    /// 浮点分项不是有限值。
    NonFiniteValue {
        candidate: CandidateId,
        field: ScoreField,
    },
    /// `known_ratio` 越界或非有限。
    InvalidKnownRatio { candidate: CandidateId, value: f32 },
    /// 双向独立 `bidirectional_known_ratio` 越界或非有限。
    InvalidBidirectionalKnownRatio { candidate: CandidateId, value: f32 },
    /// 有分数却没有 token 数。
    ScoreWithoutTokens { candidate: CandidateId },
    /// 有 token 数却没有分数。
    TokensWithoutScore { candidate: CandidateId },
    /// 右文 token 数没有对应的右文分数。
    RightTokensWithoutScore { candidate: CandidateId },
    /// 右文基线分数缺少右文分数。
    RightBaselineWithoutScore { candidate: CandidateId },
    /// 模型版本为 0,却带回了模型产物。
    MissingModelRevision,
}

impl std::fmt::Display for ScoreBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PoolRevisionMismatch { expected, actual } => {
                write!(
                    formatter,
                    "score batch pool revision {actual:?} != {expected:?}"
                )
            }
            Self::PrivacyGenerationMismatch { expected, actual } => write!(
                formatter,
                "score batch privacy generation {actual} != {expected}"
            ),
            Self::FrameMismatch { expected, actual } => {
                write!(formatter, "score batch frame {actual:?} != {expected:?}")
            }
            Self::PoolOutOfSync { frame, pool } => write!(
                formatter,
                "candidate pool revision {pool:?} != frame {frame:?}"
            ),
            Self::UnknownCandidate(id) => {
                write!(formatter, "candidate {id:?} is not in the current pool")
            }
            Self::DuplicateCandidate(id) => write!(formatter, "candidate {id:?} is scored twice"),
            Self::NonFiniteValue { candidate, field } => {
                write!(formatter, "candidate {candidate:?} {field} is not finite")
            }
            Self::InvalidKnownRatio { candidate, value } => write!(
                formatter,
                "candidate {candidate:?} known_ratio {value} is outside 0..=1"
            ),
            Self::InvalidBidirectionalKnownRatio { candidate, value } => write!(
                formatter,
                "candidate {candidate:?} bidirectional_known_ratio {value} is outside 0..=1"
            ),
            Self::ScoreWithoutTokens { candidate } => {
                write!(
                    formatter,
                    "candidate {candidate:?} has a score but no tokens"
                )
            }
            Self::TokensWithoutScore { candidate } => {
                write!(formatter, "candidate {candidate:?} has tokens but no score")
            }
            Self::RightTokensWithoutScore { candidate } => write!(
                formatter,
                "candidate {candidate:?} has right tokens but no right score"
            ),
            Self::RightBaselineWithoutScore { candidate } => write!(
                formatter,
                "candidate {candidate:?} has a right baseline without a right score"
            ),
            Self::MissingModelRevision => {
                formatter.write_str("score batch has model outputs with model revision 0")
            }
        }
    }
}

impl std::error::Error for ScoreBatchError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pool_revision: u64) -> FrameIdentity {
        FrameIdentity::new(PoolRevision(pool_revision), 9, 2, 5)
    }

    fn pool() -> CandidatePool {
        CandidatePool::with_candidates(
            PoolRevision(3),
            [
                crate::Candidate::new("你好", crate::Source::Dictionary),
                crate::Candidate::new("你吗", crate::Source::Dictionary),
                crate::Candidate::new("bad", crate::Source::EnglishDictionary),
            ],
        )
    }

    fn scored_batch() -> ScoreBatch {
        ScoreBatch {
            frame_identity: frame(3),
            model_revision: 7,
            scores: vec![
                (CandidateId(0), ModelEvidence::left_context(-1.5, 2, 1.0)),
                (CandidateId(1), ModelEvidence::unscored(0.0)),
                (CandidateId(2), ModelEvidence::left_context(-0.25, 3, 0.25)),
            ],
            completion_status: CompletionStatus::Complete,
        }
    }

    #[test]
    fn unscored_evidence_never_uses_zero_as_a_score() {
        let evidence = ModelEvidence::unscored(0.5);
        assert_eq!(evidence.candidate_logp_sum, None);
        assert_eq!(evidence.candidate_tokens, 0);
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert_eq!(evidence.bidirectional_logit, None);
        assert_eq!(evidence.intent_logits, None);
        assert_eq!(evidence.confidence, None);
        assert_eq!(evidence.known_ratio.to_bits(), 0.5f32.to_bits());
        assert!(!evidence.is_scored());
        assert!(!evidence.has_model_outputs());
        assert_eq!(evidence.candidate_mean_logp(), None);
    }

    #[test]
    fn left_context_evidence_keeps_sum_tokens_and_mean() {
        let evidence = ModelEvidence::left_context(-2.5, 3, 1.0);
        assert_eq!(evidence.candidate_logp_sum, Some(f64::from(-2.5f32)));
        assert_eq!(evidence.candidate_tokens, 3);
        assert!(evidence.is_scored());
        assert!(evidence.has_model_outputs());
        assert_eq!(
            evidence.candidate_mean_logp(),
            Some(f64::from(-2.5f32) / 3.0)
        );
        // T08 不产生右文、双向或意图分项。
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert_eq!(evidence.bidirectional_logit, None);
        assert_eq!(evidence.intent_logits, None);
    }

    #[test]
    fn right_continuation_gain_is_per_token_and_clamped() {
        let evidence =
            ModelEvidence::left_context(-2.0, 2, 1.0).with_right_continuation(-6.0, -3.0, 3);
        assert_eq!(evidence.right_logp_sum, Some(-6.0));
        assert_eq!(evidence.right_baseline_logp_sum, Some(-3.0));
        assert_eq!(evidence.right_tokens, 3);
        // (-6 - -3) / 3 = -1
        assert_eq!(evidence.right_continuation_gain(), Some(-1.0));

        // 每 token 平均后再钳位,不是先钳位再平均。
        let extreme =
            ModelEvidence::left_context(-1.0, 1, 1.0).with_right_continuation(-40.0, 0.0, 2);
        assert_eq!(extreme.right_continuation_gain(), Some(-4.0));
        let extreme =
            ModelEvidence::left_context(-1.0, 1, 1.0).with_right_continuation(40.0, 0.0, 2);
        assert_eq!(extreme.right_continuation_gain(), Some(4.0));
        // 刚好在边界内的值不被改动。
        let inside =
            ModelEvidence::left_context(-1.0, 1, 1.0).with_right_continuation(-7.5, 0.0, 2);
        assert_eq!(inside.right_continuation_gain(), Some(-3.75));
    }

    #[test]
    fn right_continuation_gain_is_missing_without_a_real_right_side() {
        // 未知右文、已知空右文、首字未知:都没有右文特征。
        for evidence in [
            ModelEvidence::left_context(-1.0, 1, 1.0),
            ModelEvidence::unscored(1.0),
        ] {
            assert_eq!(evidence.right_continuation_gain(), None);
        }
        // 没有真实 token 数时,即使两个和都在也不给增益。
        let mut evidence = ModelEvidence::left_context(-1.0, 1, 1.0);
        evidence.right_logp_sum = Some(-2.0);
        evidence.right_baseline_logp_sum = Some(-1.0);
        assert_eq!(evidence.right_continuation_gain(), None);
        // 只有一侧有值也不是完整的右文证据。
        evidence.right_tokens = 1;
        evidence.right_baseline_logp_sum = None;
        assert_eq!(evidence.right_continuation_gain(), None);
        evidence.right_baseline_logp_sum = Some(-1.0);
        evidence.right_logp_sum = None;
        assert_eq!(evidence.right_continuation_gain(), None);
    }

    #[test]
    fn with_right_continuation_never_writes_a_fake_zero() {
        // token 数为 0:没有真正续写过,三项一起保持缺失。
        let evidence =
            ModelEvidence::left_context(-1.0, 1, 1.0).with_right_continuation(-2.0, -1.0, 0);
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);

        // 非有限值不进证据:校验会把它们当错误,而不是当「0 增益」。
        let evidence =
            ModelEvidence::left_context(-1.0, 1, 1.0).with_right_continuation(f64::NAN, -1.0, 2);
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert_eq!(evidence.right_continuation_gain(), None);
    }

    #[test]
    fn well_formed_batch_passes_validation() {
        let batch = scored_batch();
        assert!(batch.validate(&frame(3), &pool()).is_ok());
        assert!(batch.is_complete());
        assert!(batch.get(CandidateId(1)).is_some_and(|e| !e.is_scored()));
    }

    #[test]
    fn validation_rejects_a_batch_from_another_frame() {
        let batch = scored_batch();
        let mut other = batch.clone();
        other.frame_identity.pool_revision = PoolRevision(4);
        assert!(matches!(
            other.validate(&frame(3), &pool()),
            Err(ScoreBatchError::PoolRevisionMismatch { .. })
        ));

        let mut other = batch.clone();
        other.frame_identity.privacy_generation = 3;
        assert!(matches!(
            other.validate(&frame(3), &pool()),
            Err(ScoreBatchError::PrivacyGenerationMismatch { .. })
        ));

        let mut other = batch.clone();
        other.frame_identity.session_incarnation = 6;
        assert!(matches!(
            other.validate(&frame(3), &pool()),
            Err(ScoreBatchError::FrameMismatch { .. })
        ));
    }

    #[test]
    fn validation_rejects_a_pool_that_is_not_the_frame_pool() {
        let stale_pool = CandidatePool::with_candidates(
            PoolRevision(2),
            [crate::Candidate::new("你好", crate::Source::Dictionary)],
        );
        assert!(matches!(
            scored_batch().validate(&frame(3), &stale_pool),
            Err(ScoreBatchError::PoolOutOfSync { .. })
        ));
    }

    #[test]
    fn validation_rejects_unknown_and_duplicate_ids() {
        let mut batch = scored_batch();
        batch
            .scores
            .push((CandidateId(9), ModelEvidence::unscored(1.0)));
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::UnknownCandidate(CandidateId(9)))
        );

        let mut batch = scored_batch();
        batch
            .scores
            .push((CandidateId(0), ModelEvidence::left_context(-1.0, 1, 1.0)));
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::DuplicateCandidate(CandidateId(0)))
        );
    }

    #[test]
    fn validation_rejects_non_finite_scores() {
        for field in [
            ScoreField::CandidateLogpSum,
            ScoreField::RightLogpSum,
            ScoreField::RightBaselineLogpSum,
            ScoreField::BidirectionalLogit,
        ] {
            let mut evidence = ModelEvidence::left_context(-1.0, 1, 1.0);
            match field {
                ScoreField::CandidateLogpSum => evidence.candidate_logp_sum = Some(f64::NAN),
                ScoreField::RightLogpSum => {
                    evidence.right_logp_sum = Some(f64::INFINITY);
                    evidence.right_tokens = 1;
                }
                ScoreField::RightBaselineLogpSum => {
                    evidence.right_logp_sum = Some(-1.0);
                    evidence.right_tokens = 1;
                    evidence.right_baseline_logp_sum = Some(f64::NEG_INFINITY);
                }
                ScoreField::BidirectionalLogit => evidence.bidirectional_logit = Some(f64::NAN),
                _ => unreachable!(),
            }
            let mut batch = scored_batch();
            batch.scores[0].1 = evidence;
            assert_eq!(
                batch.validate(&frame(3), &pool()),
                Err(ScoreBatchError::NonFiniteValue {
                    candidate: CandidateId(0),
                    field,
                })
            );
        }

        let mut batch = scored_batch();
        batch.scores[0].1.intent_logits = Some([0.0, f32::NAN, 0.0, 0.0]);
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::NonFiniteValue {
                candidate: CandidateId(0),
                field: ScoreField::IntentLogits,
            })
        );

        let mut batch = scored_batch();
        batch.scores[0].1.confidence = Some(f32::INFINITY);
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::NonFiniteValue {
                candidate: CandidateId(0),
                field: ScoreField::Confidence,
            })
        );
    }

    #[test]
    fn validation_rejects_inconsistent_scores_and_tokens() {
        let mut batch = scored_batch();
        batch.scores[1].1 = ModelEvidence::left_context(-1.0, 0, 1.0);
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::ScoreWithoutTokens {
                candidate: CandidateId(1)
            })
        );

        let mut batch = scored_batch();
        batch.scores[1].1.candidate_tokens = 2;
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::TokensWithoutScore {
                candidate: CandidateId(1)
            })
        );

        let mut batch = scored_batch();
        batch.scores[1].1.right_tokens = 2;
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::RightTokensWithoutScore {
                candidate: CandidateId(1)
            })
        );

        let mut batch = scored_batch();
        batch.scores[1].1.right_baseline_logp_sum = Some(-4.0);
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::RightBaselineWithoutScore {
                candidate: CandidateId(1)
            })
        );
    }

    #[test]
    fn validation_rejects_an_out_of_range_known_ratio() {
        for value in [f32::NAN, -0.1, 1.1] {
            let mut batch = scored_batch();
            batch.scores[1].1.known_ratio = value;
            assert!(matches!(
                batch.validate(&frame(3), &pool()),
                Err(ScoreBatchError::InvalidKnownRatio { .. })
            ));
        }
    }

    #[test]
    fn validation_rejects_an_out_of_range_bidirectional_known_ratio() {
        for value in [f32::NAN, -0.1, 1.1] {
            let mut batch = scored_batch();
            batch.scores[1].1.bidirectional_known_ratio = Some(value);
            assert!(matches!(
                batch.validate(&frame(3), &pool()),
                Err(ScoreBatchError::InvalidBidirectionalKnownRatio { .. })
            ));
        }
        let mut batch = scored_batch();
        batch.scores[1].1.bidirectional_known_ratio = Some(0.75);
        assert_eq!(batch.validate(&frame(3), &pool()), Ok(()));
    }

    #[test]
    fn validation_rejects_model_outputs_without_a_model_revision() {
        let mut batch = scored_batch();
        batch.model_revision = 0;
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::MissingModelRevision)
        );

        // 没有模型产物时,版本 0 是合法的「本帧未评分」。
        let mut skipped = ScoreBatch {
            frame_identity: frame(3),
            model_revision: 0,
            scores: vec![
                (CandidateId(0), ModelEvidence::unscored(1.0)),
                (CandidateId(1), ModelEvidence::unscored(0.5)),
            ],
            completion_status: CompletionStatus::Skipped,
        };
        assert!(skipped.validate(&frame(3), &pool()).is_ok());
        skipped.scores[0].1.confidence = Some(0.5);
        assert_eq!(
            skipped.validate(&frame(3), &pool()),
            Err(ScoreBatchError::MissingModelRevision)
        );
    }

    #[test]
    fn a_pure_bidirectional_batch_passes_strict_validation() {
        // 双向模型不产出 AR 对数概率:两个 AR 和与 token 数一起保持缺失/0。
        let evidence = ModelEvidence {
            bidirectional_logit: Some(1.25),
            intent_logits: Some([0.5, -0.5, 0.0, 0.25]),
            confidence: Some(0.78),
            known_ratio: 1.0,
            ..ModelEvidence::default()
        };
        assert_eq!(evidence.candidate_logp_sum, None);
        assert_eq!(evidence.candidate_tokens, 0);
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert!(!evidence.is_scored());
        assert!(evidence.has_model_outputs());
        let mut batch = scored_batch();
        batch.model_revision = 11;
        for (_, slot) in batch.scores.iter_mut() {
            *slot = evidence;
        }
        assert_eq!(batch.validate(&frame(3), &pool()), Ok(()));

        // 只有双向输出也算模型产物:版本 0 会被拒绝。
        batch.model_revision = 0;
        assert_eq!(
            batch.validate(&frame(3), &pool()),
            Err(ScoreBatchError::MissingModelRevision)
        );
    }

    #[test]
    fn bidirectional_probability_uses_the_given_independent_calibrator() {
        let evidence = ModelEvidence {
            bidirectional_logit: Some(2.0),
            ..ModelEvidence::default()
        };
        let identity = crate::calibration::Calibrator::identity();
        let probability = evidence.bidirectional_probability(&identity).unwrap();
        assert!((probability - 0.880_797).abs() < 1.0e-5);
        // 换成温度校准,同一个 logit 得出不同概率:校准器必须真的参与。
        let warm = crate::calibration::Calibrator::temperature(4.0).unwrap();
        let warmed = evidence.bidirectional_probability(&warm).unwrap();
        assert!(warmed < probability && warmed > 0.5);
        // 没有双向 logit 时不给概率,也不退化成 0.5。
        let missing = ModelEvidence::left_context(-1.0, 1, 1.0);
        assert_eq!(missing.bidirectional_probability(&identity), None);
        assert_eq!(missing.bidirectional_gain(&identity), None);
        // 非有限 logit 不进证据:概率与增益都保持缺失。
        let broken = ModelEvidence {
            bidirectional_logit: Some(f64::NAN),
            ..ModelEvidence::default()
        };
        assert_eq!(broken.bidirectional_probability(&identity), None);
        assert_eq!(broken.bidirectional_gain(&identity), None);
    }

    #[test]
    fn bidirectional_gain_is_bounded_monotone_and_centred_on_zero() {
        let identity = crate::calibration::Calibrator::identity();
        let gain = |logit: f64| {
            ModelEvidence {
                bidirectional_logit: Some(logit),
                ..ModelEvidence::default()
            }
            .bidirectional_gain(&identity)
            .expect("finite logit")
        };
        // 0 logit → p = 0.5 → 恰好 0 增益。
        assert_eq!(gain(0.0).to_bits(), 0f64.to_bits());
        // 单调不减,且始终落在与 AR 相同的 ±4 尺子里。
        let mut previous = f64::NEG_INFINITY;
        for step in -400..=400 {
            let logit = f64::from(step) / 10.0;
            let value = gain(logit);
            assert!(value.is_finite());
            assert!((-PER_TOKEN_GAIN_CLAMP..=PER_TOKEN_GAIN_CLAMP).contains(&value));
            assert!(value >= previous, "logit {logit} broke monotonicity");
            previous = value;
        }
        assert!(gain(-100.0) < 0.0 && gain(100.0) > 0.0);
        // 极端 logit 只钳位,不产生无穷大。
        for logit in [f64::MAX, f64::MIN, 1.0e300, -1.0e300] {
            let value = gain(logit);
            assert_eq!(value.abs(), PER_TOKEN_GAIN_CLAMP);
        }
    }

    #[test]
    fn intent_distribution_is_a_stable_softmax_over_four_classes() {
        let evidence = ModelEvidence {
            intent_logits: Some([1.0, 0.0, 0.0, 0.0]),
            ..ModelEvidence::default()
        };
        let distribution = evidence.intent_distribution().unwrap();
        let sum: f32 = distribution.iter().sum();
        assert!((sum - 1.0).abs() < 1.0e-6);
        assert_eq!(distribution[0], distribution[0].max(distribution[3]));
        assert!(distribution[0] > distribution[1]);

        // 巨大 logits 也不溢出(先减最大值)。
        let huge = ModelEvidence {
            intent_logits: Some([1.0e30, -1.0e30, 0.0, 1.0e30]),
            ..ModelEvidence::default()
        };
        let distribution = huge.intent_distribution().unwrap();
        assert!(distribution.iter().all(|value| value.is_finite()));
        assert!((distribution.iter().sum::<f32>() - 1.0).abs() < 1.0e-6);
        assert!(distribution[1] < 1.0e-6);

        // 全零 → 均匀分布。
        let uniform = ModelEvidence {
            intent_logits: Some([0.0; 4]),
            ..ModelEvidence::default()
        }
        .intent_distribution()
        .unwrap();
        assert!(uniform.iter().all(|value| (value - 0.25).abs() < 1.0e-6));

        // 缺失或非有限:显式 `None`,不给假分布。
        assert_eq!(ModelEvidence::default().intent_distribution(), None);
        let broken = ModelEvidence {
            intent_logits: Some([0.0, f32::NAN, 0.0, 0.0]),
            ..ModelEvidence::default()
        };
        assert_eq!(broken.intent_distribution(), None);
    }

    #[test]
    fn score_request_defaults_keep_edit_intent_and_keystrokes_explicit() {
        let request = ScoreRequest::new(
            frame(3),
            crate::context::SurroundingContext::default(),
            vec![ScoreCandidate::new(CandidateId(0), "你好")],
        );
        assert_eq!(
            request.edit_intent,
            crate::context::EditIntent::Continuation
        );
        assert!(request.input_raw.is_empty());
        let request = request
            .with_edit_intent(crate::context::EditIntent::ReplaceSelection)
            .with_input_raw("nihao");
        assert_eq!(
            request.edit_intent,
            crate::context::EditIntent::ReplaceSelection
        );
        assert_eq!(request.input_raw, "nihao");
    }

    #[test]
    fn language_evidence_defaults_to_zero_and_is_copy() {
        let evidence = LanguageEvidence::default();
        for value in [
            evidence.char_score,
            evidence.lexical,
            evidence.word_gain,
            evidence.left_gram,
            evidence.word_pair,
            evidence.virtual_delta,
            evidence.full_cover,
            evidence.boundary,
            evidence.right_word,
            evidence.right_char,
            evidence.end_of_clause,
        ] {
            assert_eq!(value.to_bits(), 0f64.to_bits());
        }
        let copied = evidence;
        assert_eq!(copied, evidence);
    }

    #[test]
    fn legacy_mode_counts_only_the_legacy_total() {
        // 旧适配层:没有结构化分量时 legacy_gain 是唯一权威值。
        let evidence = PersonalEvidence {
            legacy_gain: 9.5,
            structured_assembled: false,
            ..PersonalEvidence::default()
        };
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            9.5f64.to_bits()
        );
        assert_eq!(evidence.gain().to_bits(), 9.5f64.to_bits());
    }

    #[test]
    fn stale_legacy_total_is_ignored_once_components_exist() {
        // 即使忘了标 structured,只要分量存在就不再叠加旧总分。
        let evidence = PersonalEvidence {
            component_gain: 0.5,
            transition_gain: 0.25,
            legacy_gain: 9.5,
            structured_assembled: false,
            ..PersonalEvidence::default()
        };
        assert_eq!(evidence.effective_personal_total(), 0.75);
        assert!(evidence.has_scored_components());
    }

    #[test]
    fn structured_mode_never_adds_legacy_gain_again() {
        // 结构化装配:四个计分分量是权威值,legacy_gain 必须不被叠加。
        let evidence = PersonalEvidence {
            component_gain: 2.0,
            transition_gain: 3.0,
            raw_memory_gain: 4.0,
            recent_pick_gain: 5.0,
            legacy_gain: 9.5,
            structured_assembled: true,
            ..PersonalEvidence::default()
        };
        assert_eq!(evidence.effective_personal_total(), 14.0);
        assert_eq!(evidence.gain(), evidence.effective_personal_total());
    }

    #[test]
    fn index_and_domain_evidence_never_enter_the_effective_total() {
        // 索引证据是影子证据;domain_gain 只是 index_memory_gain 的子集。
        let base = PersonalEvidence {
            component_gain: 1.5,
            structured_assembled: true,
            ..PersonalEvidence::default()
        };
        let with_index = PersonalEvidence {
            index_memory_gain: 6.0,
            domain_gain: 4.0,
            ..base
        };
        assert_eq!(
            base.effective_personal_total().to_bits(),
            with_index.effective_personal_total().to_bits()
        );
        assert_eq!(with_index.effective_personal_total(), 1.5);
        // 即使 legacy_gain 也被“顺手”填写,结构化总分仍然不受影响。
        let mixed = PersonalEvidence {
            legacy_gain: 3.0,
            ..with_index
        };
        assert_eq!(mixed.effective_personal_total(), 1.5);
    }

    #[test]
    fn counts_and_unscored_evidence_do_not_create_a_gain() {
        let evidence = PersonalEvidence {
            whole_uses: 7,
            whole_confirmations: 3,
            constructed_phrase_gain: 2.0,
            english_confirmation_gain: 4.0,
            mixed_confirmation_gain: 5.0,
            neural_memory_gain: 6.0,
            index_memory_gain: 8.0,
            domain_gain: 2.0,
            ..PersonalEvidence::default()
        };
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0f64.to_bits()
        );
        assert!(!evidence.has_gain());
        assert!(evidence.has_whole_confirmation());
        assert!(!evidence.is_rejected());
    }
}
