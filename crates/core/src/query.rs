//! 候选类型与生成入口。解码见 [`crate::decoder`],读法见 [`crate::channel`]。

use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_dict::syllables::Fuzzy;

use crate::decoder::{self, Charts};
use crate::personalization::PersonalSplit;
use crate::user::{RecentPick, UserDict};

/// 展示给上层的候选。
#[derive(Clone, Debug)]
pub struct Candidate {
    pub text: String,
    /// 候选文本的切词结果;单个前缀词就是它本身。
    pub words: Vec<String>,
    /// 吃掉的音节数。
    pub consume: usize,
    pub score: f64,
    /// 各音节的原始字节区间(回删与逐段上屏用)。
    pub spans: Vec<(usize, usize)>,
    /// 覆盖整个组合输入,而不是前缀词或联想补全。
    pub full: bool,
    /// 逐音节精确命中(含简拼),未经模糊扩写;用户词不算。
    pub trusted: bool,
    /// 读法是精确读音(没有简拼、手误、模糊改动、补全)。学习的词序加分只给精确路径。
    pub exact: bool,
    /// 两个及以上精确词典词拼成的整句。没有单词条频次,保护时另设门槛。
    pub sentence: bool,
    /// 模糊改动处数;0 表示逐音节精确命中。
    pub edits: usize,
    /// 词典词频(用户独有词为 0)。精确首位保护只锁有 corpus 依据的常用词。
    pub freq: u64,
    /// 同一按键下用户对该词的有效层级(保持率加权的使用次数,首次使用不计)。
    pub level: f64,
    /// 用户词库在该键下精确学过这个词(全拼与简拼互认),可作为首位覆盖的依据。
    pub learned: bool,
    /// 命中的模糊组位掩码(0 表示精确)。
    pub groups: u8,
    /// 模糊候选的注音提示(如 `shi`);精确候选为空。
    pub hint: Option<String>,
    /// 纠正候选的学习键(原串与纠正串不同,不能从 `spans` 反推)。
    pub learn_key: Option<String>,
    /// 手误纠正产生的候选;界面上用灰字标出原拼音,学习按纠正后的键。
    pub correction: bool,
    /// 这种读法的信道代价(nat):模糊、手误、补全越多越大。重排模型只看文字,
    /// 比较候选时要把它算回去。
    pub channel: f64,
    /// `score` 里来自用户学习的部分:词的层级与词序。
    /// 重排给引擎分的权重很小,这一份要单独按完整权重算回去。
    pub personal: f64,
    /// 条件语言模型分项。只做归因,已包含在 `score` 里,不得再次加入总分。
    pub language_evidence: lueying_ranking::LanguageEvidence,
    /// 同文本/同消费终点的等价路径合并条数。只做摘要,不影响排序。
    pub(crate) merged_paths: u32,
    /// 快捷输入(日期/时间/数字金额/符号):不写词库,也不参与词级转移。
    pub quick: bool,
    /// 用户刚误选过该词、记忆仍清楚:不许占首位。
    pub rejected: bool,
    /// 显示文本是繁体时的简体规范形式。学习与左邻上下文用它,避免简繁分裂词库。
    pub learn_text: Option<String>,
    /// 表情等固定候选:不学习、不造词,也不参与模型重排。
    pub no_learn: bool,
    /// Whole English output, outside the Chinese reading/rerank slots.
    pub(crate) verbatim_english: bool,
    /// 末音节补全候选:吃掉整串输入,学习键是补全后的音节串。
    pub completion: bool,
    /// 用户在当前键下置顶的词:直接放首位,重排与快捷项都让位。
    pub pinned: bool,
    /// 与刚上屏的词在词典里接成整词;本次候选重排不得改动首位。
    pub attested_context: bool,
    /// 字面全音节已有可信词条时,把它拆成简拼的次级读法;仍可手动选。
    pub weaker_reading: bool,
    /// 句首有可用的非语气词时,仅依附前文的语气词不自动升首。
    pub needs_clause_prefix: bool,
    /// 只禁用学习首位锁，不移除普通学习加分。
    pub suppress_promotion: bool,
    /// 路径累计的模糊组学习减价(已含在 `score` 里);用于给减价加上「不许越过
    /// 最强精确读法」的天花板。
    pub relief: f64,
    /// Whole reading backed by the dictionary or every internal boundary.
    pub(crate) lexical_evidence: bool,
    /// Original head of this result set.
    pub(crate) evidence_anchor: bool,
    /// 动作候选要执行的完整命令 id;普通候选为空。动作候选不上屏文字、
    /// 不学习,选中即执行命令。
    pub action: Option<String>,
    /// 精确召回来源。`None` 表示由适配层按旧字段推断;模块生成的候选
    /// (快捷、短语、联想、表情、地址、英文、动作、近期选择)必须写明来源,
    /// 发布器据此划分固定区域与装饰。
    pub(crate) source: Option<lueying_ranking::Source>,
    /// 当前输入键下的近期选择。发布器据此提供有限的首页保留偏好。
    pub(crate) recent_pick: bool,
    /// 快捷触发项可以越过可信中文首位(旧 `keep_first` 的反面)。
    pub(crate) quick_before_head: bool,
    /// `personal` 里已经逐项拆开的来源。解码器写入每一笔的同时记在这里,
    /// 装配器只翻译、不重算;两者按同一累加顺序求和,关闭新记忆时逐位相等。
    pub(crate) personal_split: PersonalSplit,
    /// 批量装配好的结构化个人证据。`None` 表示尚未装配,适配层按
    /// [`Self::personal_split`] 现算。
    pub(crate) personal_evidence: Option<lueying_ranking::PersonalEvidence>,
}

impl Candidate {
    /// 记忆达首位阈值且允许硬锁:保护首位和重排共用此判断。
    pub fn learned_enough(&self) -> bool {
        self.learned && !self.suppress_promotion && self.level >= crate::user::PROMOTE_LEVEL
    }

    /// 学习与上下文使用的规范字形;没有简繁映射时就是显示文本。
    pub(crate) fn learning_text(&self) -> &str {
        self.learn_text.as_deref().unwrap_or(&self.text)
    }

    pub(crate) fn matches_pick(&self, pick: &RecentPick) -> bool {
        self.action.is_none()
            && !self.verbatim_english
            && self.learning_text() == pick.word
            && self
                .consume
                .checked_sub(1)
                .and_then(|end| self.spans.get(end))
                .zip(pick.spans.last())
                .is_some_and(|(span, chosen)| span.1 == chosen.1)
    }

    /// 合并另一条同文本候选丢掉的证据。分数与切分保持当前(更高分)那条,
    /// 只把「词典/用户/完成度」这些用户看不见的事实取并集。
    pub(crate) fn absorb_evidence(&mut self, other: &Self) {
        self.trusted |= other.trusted;
        self.learned |= other.learned;
        self.freq = self.freq.max(other.freq);
        self.level = self.level.max(other.level);
        // 合并只做摘要:赢家的切分、学习键、提示与纠错标记保持原样。
        self.merged_paths = self
            .merged_paths
            .saturating_add(other.merged_paths.saturating_add(1));
        // 置顶槽可能在英文召回之前就写好了文字。同文的英文召回要接管它,
        // 才能保留规范大小写与「只有明确选择才写英文记忆」的语义;其余同名
        // 中文候选仍是中文,不因撞上英文词形改变学习行为。
        if other.verbatim_english && self.pinned {
            self.verbatim_english = true;
            self.words.clear();
            self.hint = other.hint.clone();
            self.learn_key = other.learn_key.clone();
            self.source = other.source;
            self.score = other.score;
            self.full = other.full;
        }
    }

    /// 功能模块添加“整串上屏”候选的最小构造:一个区间覆盖整个原始输入,
    /// 上屏后组合结束。`quick` 保持 false,由模块按需改写。
    pub fn whole(raw_len: usize, text: impl Into<String>, score: f64) -> Self {
        let text = text.into();
        Self {
            words: vec![text.clone()],
            text,
            consume: 1,
            score,
            spans: vec![(0, raw_len)],
            full: true,
            trusted: false,
            exact: true,
            sentence: false,
            edits: 0,
            freq: 0,
            level: 0.0,
            learned: false,
            groups: 0,
            hint: None,
            learn_key: None,
            correction: false,
            channel: 0.0,
            personal: 0.0,
            language_evidence: lueying_ranking::LanguageEvidence::default(),
            merged_paths: 0,
            quick: false,
            rejected: false,
            learn_text: None,
            no_learn: false,
            verbatim_english: false,
            completion: false,
            pinned: false,
            attested_context: false,
            weaker_reading: false,
            needs_clause_prefix: false,
            suppress_promotion: false,
            relief: 0.0,
            lexical_evidence: false,
            evidence_anchor: false,
            action: None,
            source: None,
            recent_pick: false,
            quick_before_head: false,
            personal_split: PersonalSplit::default(),
            personal_evidence: None,
        }
    }

    /// 只读事件用的动作分类:文本/命令/英文/快捷/模块固定项。
    ///
    /// 只读字段,不改变候选本身;`action` 命令 id 原样带出,供物化事件记录。
    pub(crate) fn event_action(&self) -> (crate::trace::EventAction, Option<String>) {
        use crate::trace::EventAction;
        if self.action.is_some() {
            (EventAction::Command, self.action.clone())
        } else if self.verbatim_english {
            (EventAction::VerbatimEnglish, None)
        } else if self.quick {
            (EventAction::Quick, None)
        } else if self.source.is_some_and(|source| {
            matches!(
                source,
                lueying_ranking::Source::CustomPhrase
                    | lueying_ranking::Source::Emoji
                    | lueying_ranking::Source::Address
                    | lueying_ranking::Source::Prediction
                    | lueying_ranking::Source::CodeTable
            )
        }) {
            (EventAction::Module, None)
        } else {
            (EventAction::Text, None)
        }
    }

    /// 物化事件携带的完整动作:分类、命令 id、快捷/英文/模块位、禁用学习
    /// 标记、学习空间与学习键。只读,不改变候选。
    pub(crate) fn event_action_detail(&self) -> crate::trace::EventActionDetail {
        use crate::trace::EventActionDetail;
        let (kind, action_id) = self.event_action();
        EventActionDetail {
            kind,
            action_id,
            quick: self.quick,
            verbatim_english: self.verbatim_english,
            module: kind == crate::trace::EventAction::Module,
            no_learn: self.no_learn,
            learn_policy: crate::candidate_pool::learn_policy_of(self),
            learn_key: self.learn_key.clone(),
        }
    }

    /// 只读事件用的显示文本字数(饱和到 `u16::MAX`)。
    pub(crate) fn event_text_chars(&self) -> u16 {
        u16::try_from(self.text.chars().count()).unwrap_or(u16::MAX)
    }

    /// 覆盖整个输入的固定快捷候选:不学习、不参与重排,顺序由插入位置决定。
    pub fn quick(raw_len: usize, text: impl Into<String>, score: f64) -> Self {
        let mut cand = Self::whole(raw_len, text, score);
        cand.words.clear();
        cand.quick = true;
        cand.source = Some(lueying_ranking::Source::Quick);
        cand
    }
}

/// 一次构建的产物。
pub struct Built {
    pub cands: Vec<Candidate>,
}

/// 一次候选构建的全部输入。
pub(crate) struct BuildArgs<'a> {
    pub dict: &'a Dictionary,
    /// 个人数据只读视图。由 [`crate::Engine`] 按「能否暴露个人数据」选定:
    /// 受限状态是空词库,解码因此没有任何个人命中、置顶或个人加分。
    pub user: &'a UserDict,
    pub fuzzy: &'a Fuzzy,
    pub gram: Option<&'a Gram>,
    /// 上一次解码的前缀图,按键之间复用。
    pub charts: &'a mut Charts,
    /// 本次按键的音节图分析,由输入证据视图构建并复用。
    pub lattice: &'a crate::channel::Lattice,
    pub context: &'a str,
    /// 右侧正文;`None` 表示未知,`Some("")` 表示确认右侧为空。
    pub right: Option<&'a str>,
    pub previous: Option<&'a str>,
    pub raw: &'a str,
    pub keystrokes: &'a str,
    /// 当前串处于快捷模块的触发会话;触发键要秒出,不加手误读法。
    pub quick_trigger: bool,
    /// 诊断追踪器;关闭时为 `None`。
    pub trace: Option<&'a mut crate::trace::Tracer>,
    /// 诊断用的整词屏蔽视图;生产默认没有。
    pub word_mask: Option<&'a crate::mask::WordMask>,
}

/// 候选生成入口。
pub(crate) fn build(args: BuildArgs<'_>) -> Built {
    decoder::decode(args)
}
