//! TSF 诊断日志的零正文格式。
//!
//! 日志里的 `OutputDebugStringW` 与 `LUEYING_TSF_LOG` 文件都离开输入法进程,
//! 因此只允许结构化事件、长度与错误码:上屏与内联文本一律只记片段数/字数,
//! 不出现 `commit` 正文、`preedit` 正文、候选词、上下文正文、按键字符或原始拼音。
//!
//! 这里只放纯格式辅助,Linux 上也能直接单测(见文末),不依赖任何 Win32。

/// 一次上屏的片段数。只记个数:片段内容在日志里没有意义,也绝不能出现。
pub(crate) fn commit_count(commits: &[String]) -> usize {
    commits.len()
}

/// 单段上屏的片段数(`None` 或空串记 0)。写回路径一次只带一段。
pub(crate) fn commit_parts(commit: Option<&str>) -> usize {
    commit.filter(|text| !text.is_empty()).map_or(0, |_| 1)
}

/// 内联文本的字数(按字符而不是字节:字数是既有口径,也不随编码变化)。
pub(crate) fn preedit_chars(preedit: &str) -> usize {
    preedit.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 诊断摘要不得带出正文:上屏词、内联拼音与上下文文本都只在内存里。
    #[test]
    fn summaries_never_carry_text() {
        let commits = vec!["秘密密码".to_string()];
        let summary = format!(
            "上屏段={} commit段={} 内联字={}",
            commit_count(&commits),
            commit_parts(Some("秘密密码")),
            preedit_chars("mima")
        );
        assert_eq!(summary, "上屏段=1 commit段=1 内联字=4");
        for secret in "秘密密码".chars() {
            assert!(
                !summary.contains(secret),
                "诊断摘要泄露了正文: {secret} in {summary}"
            );
        }
        assert!(!summary.contains("mima"), "内联拼音不得进日志: {summary}");
        assert_eq!(commit_parts(None), 0);
        assert_eq!(commit_parts(Some("")), 0);
        // 中文按字计数,不按 UTF-8 字节。
        assert_eq!(preedit_chars("你好"), 2);
    }

    /// 源码静态自检:TSF 目录里的日志调用不得带 `{:?}`。
    ///
    /// `{:?}` 会把 `String`/`Vec<String>` 原样打出来,最近几处正文泄漏都是
    /// 这么进来的。这里扫源码本身,新增日志误用 Debug 格式会当场失败。
    #[test]
    fn diagnostics_use_no_debug_format() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut checked = 0;
        for file in rust_files(&root) {
            let text = std::fs::read_to_string(&file).expect("read tsf source");
            for (at, _) in text.match_indices("log(&format!(") {
                let rest = &text[at..];
                let end = rest.find("));").map_or(rest.len(), |end| end + 3);
                let call = &rest[..end];
                assert!(
                    !call.contains("{:?}"),
                    "{} 的日志带了 Debug 正文: {call}",
                    file.display()
                );
                checked += 1;
            }
        }
        assert!(checked > 10, "只找到 {checked} 处日志调用,自检失效");
    }

    fn rust_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }
}
