//! UIA 回退上下文的清洗:去掉尾部占位符,剥掉当前预编辑。
//!
//! Chrome 之类的宿主把整页文档暴露成一个带 TextPattern 的 Document;它的
//! 选区可能停在组句文本之后,还把整页 UI 与当前拼音一起读回来。组句还没
//! 上屏,当前预编辑不能混进「左邻文本」,否则模型会拿它当上文重排。

/// 去掉 UIA 文本末尾的对象占位符(U+FFFC)和空白。
///
/// 它们不是左邻文字,但足以让 `ends_with(preedit)` 失配,把当前拼音带进
/// 模型上下文。
pub fn trim_tail(text: &mut String) {
    while let Some(c) = text.chars().next_back() {
        if c == '\u{fffc}' || c.is_whitespace() {
            text.pop();
        } else {
            break;
        }
    }
}

/// 清理 UIA 读回来的文本:只留光标左侧的真实文字,剥掉尾部预编辑。
///
/// 预编辑可能被重复读回(占位符夹在中间),所以整串比对、逐次剥,剥完
/// 再清一次尾部占位符。预编辑出现在中间时原样保留。
pub fn context_before_preedit(text: &str, preedit: &str) -> String {
    let mut text = text.to_string();
    trim_tail(&mut text);
    if !preedit.is_empty() {
        while text.ends_with(preedit) {
            text.truncate(text.len() - preedit.len());
            trim_tail(&mut text);
        }
    }
    text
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
            "整页界面"
        );
        assert_eq!(
            context_before_preedit("我们今天 hou \u{fffc}", "hou"),
            "我们今天"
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
    fn a_preedit_repeated_at_the_tail_is_stripped_every_time() {
        // 占位符夹在两次预编辑之间:逐次剥完,不留残余拼音。
        assert_eq!(context_before_preedit("前面 hou\u{fffc}hou", "hou"), "前面");
        assert_eq!(context_before_preedit("hou hou", "hou"), "");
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
