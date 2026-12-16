//! 用户词库的**显式文件边界**:整份快照原子替换,只在用户主动动作时写盘。
//!
//! 安全边界(Codex 终审 §5.2 / 规格 4.9):
//!
//! * **禁止自动学习明文旁路**:这里不再有任何后台定时保存线程。自动学习
//!   (`SharedUser::learn*`)只改内存,绝不因为修订号变化就导出明文 TSV;
//!   进程里不存在按秒轮询、按学习事件触发的后台 export。
//! * **显式用户触发**:写盘只剩 [`flush`],只由用户在设置里导入词库或显式
//!   退出这类边界调用(见 `server_request` 的 `ImportUser` / `Shutdown`)。
//!   `ExportUser` 只是把文本放回应答,由设置进程按用户选择另存文件,
//!   不在输入服务里落盘。
//! * **原子替换**:临时文件写完 `fsync` 再改名,目标路径始终是完整快照;
//!   临时文件与目标同目录,失败不会留下半份词库。
//!
//! 文本导入导出格式仍是词库的交换格式:手工备份、清空与迁移都走它。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lueying_core::{SharedUser, UserDict};

/// 显式写盘与「清空/退出」的同步落盘不能同时写。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 用户词库路径(`%LOCALAPPDATA%\lueying\user.tsv`),目录随之创建。
///
/// 只用于显式导入/导出边界与读取既有词库;创建目录本身不写任何词库内容。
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

/// 显式用户文件边界:立即整份写出(手工导入词库、显式退出)。
///
/// 这是本模块**唯一**的写盘入口。自动学习不会调用它,也没有任何后台线程
/// 会调用它;调用方必须能指出对应的用户动作。失败只打印聚合错误,不含正文。
pub(super) fn flush(user: &SharedUser, path: &Path) {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let text = user.read().unwrap_or_else(|p| p.into_inner()).export();
    if let Err(e) = write(path, &text) {
        println!("用户词库 {} 写入失败: {e}", path.display());
    }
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
    use super::*;
    use std::sync::{Arc, RwLock};

    fn shared(user: UserDict) -> SharedUser {
        Arc::new(RwLock::new(user))
    }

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

    #[test]
    fn automatic_learning_never_writes_plaintext_without_an_explicit_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let user = shared(UserDict::new());
        // 模拟自动学习:修订号持续变化,内存里有内容。
        for round in 0..64 {
            user.write()
                .unwrap()
                .learn(&format!("ni{round}"), "你");
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(
            !path.exists(),
            "自动学习绝不能触发后台明文 export/落盘"
        );
        assert!(std::fs::read_dir(directory.path()).unwrap().next().is_none());
        // 只有显式边界才写盘。
        super::flush(&user, &path);
        let text = std::fs::read_to_string(&path).expect("显式边界写盘");
        assert!(text.contains('你'));
    }

    #[test]
    fn explicit_flush_is_idempotent_and_atomic() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let user = shared(UserDict::new());
        super::flush(&user, &path);
        assert!(path.exists());
        super::flush(&user, &path);
        // 只剩目标文件,临时文件已被原子改名。
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
