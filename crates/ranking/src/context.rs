//! 双侧上下文与编辑锚点。
//!
//! 左文与右文分开保存,禁止拼接成一个 `context`(蓝图第 23 章第 8 条)。
//! `Unknown` 表示这一侧无法取得;`Known("")` 表示已经确认这一侧为空。两者
//! 对边界判断不同,不能用一个空串同时表示。Phase 3 补上采集来源、锚点版本、
//! 序号与私密状态。

/// 编辑意图(规格 5.8)。
///
/// 同一个候选在不同编辑场景下含义不同:「句首补词」「句中插入」「选区替换」
/// 「局部补全」需要模型看不同的输入段。这里只有四种稳定取值,默认是普通续写,
/// 因此所有既有构造器不写这一项时行为不变。
///
/// 选区替换是唯一会让宿主正文"消失"的场景:被替换的选区文本在提交后不复
/// 存在,**绝不能**当成仍然存在的右文。见 [`SurroundingContext::for_replacement`]。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum EditIntent {
    /// 普通续写:没有任何编辑锚点证据。默认值。
    #[default]
    Continuation,
    /// 句首补词或句中插入:有可靠的非空右文,且不是选区替换。
    Insert,
    /// 选区替换:宿主当前有非空选区,光标之间的文本即将被候选替换。
    ReplaceSelection,
    /// 局部补全:本次输入接着本会话刚提交的局部片段继续。
    LocalCompletion,
}

impl EditIntent {
    /// 稳定的无文本标签,诊断与测试共用。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continuation => "continuation",
            Self::Insert => "insert",
            Self::ReplaceSelection => "replace_selection",
            Self::LocalCompletion => "local_completion",
        }
    }

    /// 意图四分类头的类下标。顺序与模型权重绑定,不得重排。
    pub const fn index(self) -> usize {
        match self {
            Self::Continuation => 0,
            Self::Insert => 1,
            Self::ReplaceSelection => 2,
            Self::LocalCompletion => 3,
        }
    }
}

/// 一侧正文。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ContextSide {
    /// 无法取得这一侧文本。
    #[default]
    Unknown,
    /// 已取得的正文;空串表示确认该侧为空。
    Known(String),
}

impl ContextSide {
    /// 是否已经取得(包括确认空串)。
    pub fn is_known(&self) -> bool {
        matches!(self, Self::Known(_))
    }

    /// 已取得的正文;未知侧返回 `None`。
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Known(text) => Some(text),
        }
    }

    /// 已确认非空的正文。
    pub fn non_empty(&self) -> Option<&str> {
        self.text().filter(|text| !text.is_empty())
    }

    /// 已确认该侧为空。
    pub fn is_known_empty(&self) -> bool {
        self.text().is_some_and(str::is_empty)
    }

    /// 用可选的采集结果构造:`Some` 是确认结果,`None` 是未知。
    pub fn from_known(text: Option<impl Into<String>>) -> Self {
        text.map_or(Self::Unknown, |text| Self::Known(text.into()))
    }
}

/// 正文的采集来源。只用于诊断与合并优先级,不改变正文语义。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextSource {
    Tsf,
    Uia,
    LocalCommit,
    External,
}

/// 光标两侧正文及相关版本。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SurroundingContext {
    pub left: ContextSide,
    pub right: ContextSide,

    pub left_source: Option<ContextSource>,
    pub right_source: Option<ContextSource>,

    /// 焦点代次:换输入框或隐私状态变化时递增。
    pub epoch: u64,
    /// 同一代次内的采集序号;晚到的旧查询据此丢弃。
    pub sequence: u64,
    /// 私密输入:不得保留或使用任何正文。
    pub private: bool,

    /// 本次编辑的意图。默认 [`EditIntent::Continuation`]。
    ///
    /// 不参与 [`Self::mode`] 的正文组合判断,只描述「这些正文该怎么解释」。
    pub edit_intent: EditIntent,
}

impl Default for SurroundingContext {
    /// 引擎刚建立、还没有任何宿主读数:左文尚未确认,按旧的句首行为处理;
    /// 右文未知,不启动右边界评分。
    fn default() -> Self {
        Self {
            left: ContextSide::Known(String::new()),
            right: ContextSide::Unknown,
            left_source: None,
            right_source: None,
            epoch: 0,
            sequence: 0,
            private: false,
            edit_intent: EditIntent::Continuation,
        }
    }
}

/// 双侧正文的实际组合形态。按非空正文计算,不把 `Unknown` 当成空串。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextMode {
    Empty,
    LeftOnly,
    RightOnly,
    Both,
}

impl SurroundingContext {
    /// 两侧都确认为空。
    pub fn empty() -> Self {
        Self {
            left: ContextSide::Known(String::new()),
            right: ContextSide::Known(String::new()),
            ..Self::default()
        }
    }

    /// 只有左文;右文未知。旧宿主没有右文采集能力时使用。
    pub fn left_only(left: impl Into<String>) -> Self {
        Self {
            left: ContextSide::Known(left.into()),
            right: ContextSide::Unknown,
            left_source: Some(ContextSource::External),
            ..Self::default()
        }
    }

    /// 左文与已采集的右文。
    pub fn with_right(left: impl Into<String>, right: impl Into<String>) -> Self {
        Self {
            left: ContextSide::Known(left.into()),
            right: ContextSide::Known(right.into()),
            left_source: Some(ContextSource::External),
            right_source: Some(ContextSource::External),
            ..Self::default()
        }
    }

    /// 显式标注编辑意图。默认构造器不写这一项时保持普通续写。
    pub fn with_edit_intent(mut self, intent: EditIntent) -> Self {
        self.edit_intent = intent;
        self
    }

    /// 选区替换场景:左文是选区之前、右文是选区之后。
    ///
    /// 被替换的选区文本既不属于左文也不属于右文:它在候选上屏后就不存在,
    /// **绝不能**当成仍然存在的右文写进 `right`。调用方只能传「选区之后」的
    /// 真实右文(没有就传空串)。
    pub fn for_replacement(left: impl Into<String>, right: impl Into<String>) -> Self {
        Self::with_right(left, right).with_edit_intent(EditIntent::ReplaceSelection)
    }

    /// 由宿主事实推断编辑意图。
    ///
    /// 优先级固定,先匹配到的分支生效:
    ///
    /// 1. 选区非空 → [`EditIntent::ReplaceSelection`](被替换正文不是右文);
    /// 2. 有局部已提交前缀 → [`EditIntent::LocalCompletion`];
    /// 3. 右文确认为非空 → [`EditIntent::Insert`];
    /// 4. 其余 → [`EditIntent::Continuation`]。
    pub fn infer_edit_intent(
        &self,
        selection_non_empty: bool,
        has_local_prefix: bool,
    ) -> EditIntent {
        if selection_non_empty {
            EditIntent::ReplaceSelection
        } else if has_local_prefix {
            EditIntent::LocalCompletion
        } else if self.has_right_text() {
            EditIntent::Insert
        } else {
            EditIntent::Continuation
        }
    }

    /// 左文正文;未知时为空串。只用于确实需要文本的旧接口。
    pub fn left_text(&self) -> &str {
        self.left.text().unwrap_or_default()
    }

    /// 右文正文;未知时返回 `None`。空串表示确认右侧为空。
    pub fn right_text(&self) -> Option<&str> {
        self.right.text()
    }

    /// 是否采集到了右文(即使为空串)。
    pub fn has_right(&self) -> bool {
        self.right.is_known()
    }

    /// 是否存在需要参与排序的右文正文。
    pub fn has_right_text(&self) -> bool {
        self.right.non_empty().is_some()
    }

    /// 左文字符数,与旧 `CONTEXT_KEEP` 的口径一致。
    pub fn left_chars(&self) -> usize {
        self.left_text().chars().count()
    }

    /// 按实际非空正文计算上下文模式。
    pub fn mode(&self) -> ContextMode {
        let left = self.left.non_empty().is_some();
        let right = self.right.non_empty().is_some();
        match (left, right) {
            (false, false) => ContextMode::Empty,
            (true, false) => ContextMode::LeftOnly,
            (false, true) => ContextMode::RightOnly,
            (true, true) => ContextMode::Both,
        }
    }

    /// 私密状态:丢弃两侧正文与来源,只保留版本号。
    ///
    /// 编辑意图一并回到 [`EditIntent::Continuation`]:私密输入没有可用的宿主
    /// 选区证据,不能借替换/插入语义反推正文。
    pub fn clear_for_private(&mut self) {
        self.left = ContextSide::Unknown;
        self.right = ContextSide::Unknown;
        self.left_source = None;
        self.right_source = None;
        self.edit_intent = EditIntent::Continuation;
        self.private = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_known_empty_stay_distinct() {
        let unknown = SurroundingContext::default();
        assert!(!unknown.left.is_known() || unknown.left.is_known_empty());
        assert!(!unknown.right.is_known());
        assert_eq!(unknown.mode(), ContextMode::Empty);

        let empty = SurroundingContext::empty();
        assert!(empty.left.is_known_empty());
        assert!(empty.right.is_known_empty());
        assert_eq!(empty.mode(), ContextMode::Empty);

        let right_only = SurroundingContext {
            left: ContextSide::Known(String::new()),
            right: ContextSide::Known("计算结果".into()),
            ..SurroundingContext::default()
        };
        assert_eq!(right_only.mode(), ContextMode::RightOnly);
        assert!(right_only.has_right());
        assert!(right_only.has_right_text());
    }

    #[test]
    fn left_and_right_are_never_concatenated() {
        let context = SurroundingContext::with_right("我喜欢", "的天气");
        assert_eq!(context.left_text(), "我喜欢");
        assert_eq!(context.right_text(), Some("的天气"));
        assert_eq!(context.mode(), ContextMode::Both);
    }

    #[test]
    fn edit_intent_defaults_to_continuation_everywhere() {
        assert_eq!(EditIntent::default(), EditIntent::Continuation);
        for context in [
            SurroundingContext::default(),
            SurroundingContext::empty(),
            SurroundingContext::left_only("我"),
            SurroundingContext::with_right("我", "吗"),
        ] {
            assert_eq!(context.edit_intent, EditIntent::Continuation);
        }
        // 标签与类下标稳定,模型权重按这个顺序绑定。
        assert_eq!(EditIntent::Continuation.index(), 0);
        assert_eq!(EditIntent::Insert.index(), 1);
        assert_eq!(EditIntent::ReplaceSelection.index(), 2);
        assert_eq!(EditIntent::LocalCompletion.index(), 3);
        assert_eq!(EditIntent::Insert.as_str(), "insert");
    }

    #[test]
    fn replacement_never_treats_the_selection_as_right_text() {
        // 用户选中了「讨厌」,候选上屏后它就不存在了:右文只能是选区之后的正文。
        let context = SurroundingContext::for_replacement("我喜欢", "的天气");
        assert_eq!(context.edit_intent, EditIntent::ReplaceSelection);
        assert_eq!(context.left_text(), "我喜欢");
        assert_eq!(context.right_text(), Some("的天气"));
        assert!(
            !context.right_text().unwrap_or_default().contains("讨厌"),
            "被替换的选区文本绝不能当成仍然存在的右文"
        );
        // 选区之后没有正文时,右文是确认为空的空串。
        let tail = SurroundingContext::for_replacement("我喜欢", "");
        assert!(tail.right.is_known_empty());
        assert!(!tail.has_right_text());
        assert_eq!(tail.mode(), ContextMode::LeftOnly);
    }

    #[test]
    fn inferred_edit_intent_follows_one_fixed_priority() {
        let with_right = SurroundingContext::with_right("我", "吗");
        let no_right = SurroundingContext::left_only("我");
        let empty_right = SurroundingContext::with_right("我", "");
        // 1. 选区非空最优先,即使同时有局部前缀。
        assert_eq!(
            with_right.infer_edit_intent(true, true),
            EditIntent::ReplaceSelection
        );
        // 2. 有局部前缀 → 局部补全。
        assert_eq!(
            with_right.infer_edit_intent(false, true),
            EditIntent::LocalCompletion
        );
        // 3. 右文确认为非空 → 句中插入(未知与确认空右文都不算)。
        assert_eq!(
            with_right.infer_edit_intent(false, false),
            EditIntent::Insert
        );
        assert_eq!(
            no_right.infer_edit_intent(false, false),
            EditIntent::Continuation
        );
        assert_eq!(
            empty_right.infer_edit_intent(false, false),
            EditIntent::Continuation
        );
    }

    #[test]
    fn private_context_drops_both_sides_and_the_edit_intent() {
        let mut context = SurroundingContext::for_replacement("我喜欢", "的天气");
        context.clear_for_private();
        assert_eq!(context.left, ContextSide::Unknown);
        assert_eq!(context.right, ContextSide::Unknown);
        assert_eq!(context.edit_intent, EditIntent::Continuation);
        assert!(context.private);
    }
}
