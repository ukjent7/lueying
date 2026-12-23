//! 设置窗仍可打开、清空历史打字记录。
use std::path::{Path, PathBuf};
pub fn dir() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("lueying")
            .join("typing"),
    )
}
const CLEAN_FILE: &str = "typing-log.tsv";
const EDIT_FILE: &str = "typing-edits.tsv";
/// 清空记录:删掉两份记录文件,缺失的不算错。
pub fn clear(dir: &Path) -> std::io::Result<()> {
    for name in [CLEAN_FILE, EDIT_FILE] {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
