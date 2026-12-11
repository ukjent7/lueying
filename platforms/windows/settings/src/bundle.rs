//! 配置备份包:本机配置与词库打成一份文本,设置窗「备份」导出与导入共用同一格式。
//!
//! 每块以 `### begin: <名字> <行数>` 开头、`### end: <名字>` 收尾。写入端写
//! 出与声明完全相同的行数,读取端只取这个行数并紧接检查配对的结束行:块内
//! 出现任何 `###` 标记都不影响解析,声明行数不对就整块丢弃,绝不把结束行
//! 当成内容。
//!
//! 文本按行切分,行尾统一为 `\n`:写入时按 `\n` 切,读取时用
//! [`str::lines`],因此 `\r\n` 读回成 `\n`,行尾多余的一个 `\r` 视为行尾
//! 的一部分被去掉。空块不写内容行,块内容末尾的空行原样保留,所以
//! `""`、`"x"`、`"x\n"`、`"x\n\n"` 都能原样往返。
//!
//! 块名里的 `\`、换行与回车按 `\\`、`\n`、`\r` 转义,名字本身可以是任意
//! 单行或多行文本,不会破坏文件头。

/// 载荷的文件头;解析时先认它。
pub const HEADER: &str = "### lueying-backup v1";

const BEGIN: &str = "### begin: ";
const END: &str = "### end: ";

/// 打包:每块先写名字与行数,再逐行写内容,最后写配对的结束行。
pub fn pack(blocks: &[(String, String)]) -> String {
    let mut out = String::from(HEADER);
    out.push('\n');
    for (name, content) in blocks {
        let name = escape_name(name);
        let lines: Vec<&str> = if content.is_empty() {
            Vec::new()
        } else {
            content.split('\n').collect()
        };
        out.push_str(BEGIN);
        out.push_str(&name);
        out.push(' ');
        out.push_str(&lines.len().to_string());
        out.push('\n');
        for line in &lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(END);
        out.push_str(&name);
        out.push('\n');
    }
    out
}

/// 解包:只读声明数量的行,下一行必须是配对的 `### end:`;不配对或输入被
/// 截断时整块跳过,继续找下一块。
pub fn unpack(text: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some(rest) = lines[index].strip_prefix(BEGIN) else {
            index += 1;
            continue;
        };
        index += 1;
        let Some((escaped, count)) = rest.rsplit_once(' ') else {
            continue;
        };
        let Some(name) = unescape_name(escaped) else {
            continue;
        };
        let Ok(count) = count.parse::<usize>() else {
            continue;
        };
        let Some(end) = index.checked_add(count) else {
            continue;
        };
        let Some(footer) = end.checked_add(1) else {
            continue;
        };
        // 先看有没有足够的行,再比对结束行;截断的块按坏块跳过。
        let intact = footer <= lines.len() && lines[end].strip_prefix(END) == Some(escaped);
        if !intact {
            continue;
        }
        let content = lines[index..end].join("\n");
        files.push((name, content));
        index = footer;
    }
    files
}

/// 是否是本格式的载荷;文件头必须独占第一行。
pub fn is_bundle(text: &str) -> bool {
    text.lines().next() == Some(HEADER)
}

/// 块名转义:反斜杠、换行与回车不出现在标记行里。
fn escape_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

/// 块名反转义;不认识的转义序列说明这一块已损坏。
fn unescape_name(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
#[path = "bundle_tests.rs"]
mod tests;
