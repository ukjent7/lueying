//! 用户词库落盘:整份快照原子替换,学习结果跨重启保留。
//!
//! 写盘在独立线程里按修订号检查,按键路径只碰内存。临时文件写完再改名,
//! 目标路径始终是完整快照。文本导入导出格式是词库的交换格式，备份、清空与迁移都走它。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use lueying_core::{SharedUser, UserDict};

const CHECK_EVERY: Duration = Duration::from_secs(1);

/// 保存线程与「清空/退出」的同步落盘不能同时写。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 用户词库路径(`%LOCALAPPDATA%\lueying\user.tsv`),目录随之创建。
pub(super) fn path() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let dir = base.join("lueying");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("user.tsv"))
}

/// 读入已有词库;文件缺失或损坏都从空开始。
pub(super) fn load(path: &Path) -> UserDict {
    let mut user = UserDict::new();
    match std::fs::read_to_string(path) {
        Ok(text) => {
            user.import(&text);
            println!("用户词库 ← {}", path.display());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => println!("用户词库 {} 读取失败: {error}", path.display()),
    }
    user
}

/// 每秒检查一次修订号,有变化就整份写出。
pub(super) fn spawn(user: SharedUser, path: PathBuf) {
    // 在起线程前取基准,避免线程启动晚于第一次学习而漏存。
    let mut saved = revision(&user);
    std::thread::Builder::new()
        .name("lueying-user-save".into())
        .spawn(move || {
            loop {
                std::thread::sleep(CHECK_EVERY);
                let rev = revision(&user);
                if rev == saved {
                    continue;
                }
                // 拿到写锁后再确认修订号:清空/退出刚写过时不能把旧内容盖回去。
                match write_if_current(&user, &path, rev) {
                    Ok(true) => saved = rev,
                    Ok(false) => {}
                    Err(e) => println!("用户词库 {} 写入失败: {e}", path.display()),
                }
            }
        })
        .expect("启动用户词库保存线程失败");
}

fn revision(user: &SharedUser) -> u64 {
    user.read().unwrap_or_else(|p| p.into_inner()).revision()
}

/// 立即整份写出(清空词库、退出前),不等待每秒检查。
pub(super) fn flush(user: &SharedUser, path: &Path) {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let text = user.read().unwrap_or_else(|p| p.into_inner()).export();
    if let Err(e) = write(path, &text) {
        println!("用户词库 {} 写入失败: {e}", path.display());
    }
}

/// 修订号仍然是 `rev` 才写,避免保存线程用旧快照覆盖刚清空的词库。
fn write_if_current(user: &SharedUser, path: &Path, rev: u64) -> std::io::Result<bool> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if revision(user) != rev {
        return Ok(false);
    }
    let text = user.read().unwrap_or_else(|p| p.into_inner()).export();
    write(path, &text)?;
    Ok(true)
}

/// 用同目录的独立临时文件写完落盘，再原子替换目标文件。
fn write(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn save_replaces_snapshot_even_if_old_temp_path_is_blocked() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        std::fs::create_dir(path.with_extension("tsv.tmp")).unwrap();
        super::write(&path, "旧词库\n").unwrap();
        super::write(&path, "新词库\n").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "新词库\n");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}
