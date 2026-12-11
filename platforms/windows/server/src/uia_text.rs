//! UIA 回退上下文的清洗:去掉尾部占位符,剥掉当前预编辑。
//!
//! Chrome 之类的宿主把整页文档暴露成一个带 TextPattern 的 Document;它的
//! 选区可能停在组句文本之后,还把整页 UI 与当前拼音一起读回来。组句还没
//! 上屏,当前预编辑不能混进「左邻文本」,否则模型会拿它当上文重排。

/// 去掉 UIA 尾部的占位符，将末尾空白折叠为一个词边界。
pub fn trim_tail(text: &mut String) {
    let trimmed = text.trim_end_matches(|c: char| c == '\u{fffc}' || c.is_whitespace());
    let keep_space = !trimmed.is_empty() && text[trimmed.len()..].starts_with(char::is_whitespace);
    text.truncate(trimmed.len());
    if keep_space {
        text.push(' ');
    }
}

/// 清理 UIA 读回来的文本，只剥离一次光标处的预编辑。
pub fn context_before_preedit(text: &str, preedit: &str) -> String {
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
}
