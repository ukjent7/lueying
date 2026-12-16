//! UIA 回退上下文的清洗:去掉尾部占位符,剥掉当前预编辑。
//!
//! Chrome 之类的宿主把整页文档暴露成一个带 TextPattern 的 Document;它的
//! 选区可能停在组句文本之后,还把整页 UI 与当前拼音一起读回来。组句还没
//! 上屏,当前预编辑不能混进「左邻文本」,否则模型会拿它当上文重排。

/// 文本相对光标的位置。只在能确认预编辑泄漏的一侧删除对应文字。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeState {
    Before,
    After,
}

/// 去掉 UIA 尾部的占位符，将末尾空白折叠为一个词边界。
pub fn trim_tail(text: &mut String) {
    let trimmed = text.trim_end_matches(|c: char| c == '\u{fffc}' || c.is_whitespace());
    let keep_space = !trimmed.is_empty() && text[trimmed.len()..].starts_with(char::is_whitespace);
    text.truncate(trimmed.len());
    if keep_space {
        text.push(' ');
    }
}

/// 清理 UIA 读回来的左侧文本，只剥离一次光标处的预编辑。
pub fn context_before_preedit(text: &str, preedit: &str) -> String {
    context_after_preedit(text, preedit, RangeState::Before)
}

/// 清理 UIA 读回的一侧文本。
///
/// `Before`:选区/组句必须停在文本末尾才剥离尾部预编辑,与旧行为一致。
/// `After`:只有文本确实以预编辑开头时才剥离,禁止仅凭前缀相同删除真实正文。
pub fn context_after_preedit(text: &str, preedit: &str, state: RangeState) -> String {
    match state {
        RangeState::Before => context_before_preedit_impl(text, preedit),
        RangeState::After => {
            // 预编辑必须在词边界结束;`hou` 不能从 `house` 里删掉真实正文。
            let leaked = !preedit.is_empty()
                && text.strip_prefix(preedit).is_some_and(|rest| {
                    rest.chars()
                        .next()
                        .is_none_or(|ch| !ch.is_ascii_alphanumeric())
                });
            let mut context = if leaked {
                text.strip_prefix(preedit).unwrap_or(text)
            } else {
                text
            };
            // 确认泄漏时,组句占位符紧跟在预编辑之后一并去掉;不折叠真实空格/换行。
            if leaked {
                context = context.trim_start_matches('\u{fffc}');
            }
            context.to_owned()
        }
    }
}

fn context_before_preedit_impl(text: &str, preedit: &str) -> String {
    let end = text.trim_end_matches(|c: char| c == '\u{fffc}' || c.is_whitespace());
    let context = if preedit.is_empty() {
        text
    } else {
        text.strip_suffix(preedit)
            .or_else(|| end.strip_suffix(preedit))
            .unwrap_or(text)
    };
    let mut context = context.to_owned();
    trim_tail(&mut context);
    context
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_selection_drops_the_object_marker_and_the_preedit() {
        // Chrome 的 Document 选择:整页 UI 之后紧跟当前预编辑 `hou`,
        // 末尾还留着对象占位符与换行。
        assert_eq!(
            context_before_preedit("整页界面 hou\u{fffc}\n", "hou"),
            "整页界面 "
        );
        assert_eq!(
            context_before_preedit("我们今天 hou \u{fffc}", "hou"),
            "我们今天 "
        );
        // 没有预编辑时也要清掉尾部占位符。
        assert_eq!(
            context_before_preedit("他们走了\u{fffc}\u{fffc}", ""),
            "他们走了"
        );
        // 空文本、只有占位符。
        assert_eq!(context_before_preedit("\u{fffc}\u{fffc}", "hou"), "");
    }

    #[test]
    fn a_repeated_preedit_is_stripped_once() {
        assert_eq!(context_before_preedit("abcabc", "abc"), "abc");
        assert_eq!(
            context_before_preedit("前面 hou\u{fffc}hou", "hou"),
            "前面 hou"
        );
        assert_eq!(context_before_preedit("hou hou", "hou"), "hou ");
    }

    #[test]
    fn context_keeps_a_trailing_word_boundary() {
        assert_eq!(context_before_preedit("I use ", ""), "I use ");
        assert_eq!(context_before_preedit("I use   ", "hou"), "I use ");
        assert_eq!(context_before_preedit("I use hou", "hou"), "I use ");
    }

    #[test]
    fn a_preedit_in_the_middle_of_the_real_text_is_left_alone() {
        assert_eq!(
            context_before_preedit("他说 hou 是英文", "hou"),
            "他说 hou 是英文"
        );
        // 尾部只是长得像预编辑的半截串,不能截。
        assert_eq!(context_before_preedit("他们说h", "hou"), "他们说h");
    }

    #[test]
    fn trim_tail_only_touches_placeholder_and_whitespace() {
        let mut text = String::from("  左邻\u{fffc} \t\n");
        trim_tail(&mut text);
        assert_eq!(text, "  左邻");
        let mut keep = String::from("左邻。");
        trim_tail(&mut keep);
        assert_eq!(keep, "左邻。");
    }
    #[test]
    fn right_side_only_strips_a_confirmed_preedit_prefix() {
        assert_eq!(
            context_after_preedit("的天气 hou", "hou", RangeState::After),
            "的天气 hou"
        );
        assert_eq!(
            context_after_preedit("hou的天气", "hou", RangeState::After),
            "的天气"
        );
        // 只是前缀相同,不是光标处的预编辑:保留真实正文。
        assert_eq!(
            context_after_preedit("house 的天气", "hou", RangeState::After),
            "house 的天气"
        );
        assert_eq!(
            context_after_preedit("\u{fffc}的天气", "", RangeState::After),
            "\u{fffc}的天气"
        );
    }

    #[test]
    fn before_and_after_state_do_not_mix() {
        assert_eq!(
            context_after_preedit("前面 hou", "hou", RangeState::Before),
            "前面 "
        );
        assert_eq!(
            context_after_preedit("hou 后面", "hou", RangeState::After),
            " 后面"
        );
    }
}
