//! 用户词库的**显式文件边界**:整份快照原子替换,只在用户主动动作时写盘。
//!
//! 安全边界(Codex 终审 §5.2 / 规格 4.9 / Phase 2 §2 第 (10) 条 / R17D):
//!
//! * **禁止自动学习明文旁路**:这里不再有任何后台定时保存线程。生产模式下
//!   自动学习与 ACK 只推进确认事件,不改共享词库;落盘只发生在显式管理维护
//!   (导入词库、用户迁移旧档案)时。
//! * **按来源分层**:文件里只允许出现显式手工词条。`UserDict::export` 已经
//!   硬过滤 `Auto`(引擎自动确认)与 `Legacy`(来源不明的旧档案),本模块
//!   再只走这一个入口写盘,因此即使外层误调导出也拿不到自动证据。
//! * **旧档案只读隔离**:没有 v2 来源头的 TSV 视为「来源不明」,只做隔离
//!   导入(`UserDict::import_legacy_quarantined`),既能用于本次输入的排名,
//!   又**不会**被自动重写回磁盘、也不会混进自动层。用户显式迁移后才转成
//!   手工词条(`UserDict::adopt_legacy_entries`)。
//! * **读取失败/损坏一律 fail-closed**:无头、损坏、读错都不进 manual,
//!   `overwrite_allowed` 为假;原件保持不动,等用户处理。
//! * **写前重验目标来源**:[`save_manual`] 在真正写盘前重新读取目标文件并
//!   校验来源与可解析性;运行期缓存的状态不能替代这一次检查。
//! * **原子替换**:临时文件写完 `fsync` 再改名,目标路径始终是完整快照;
//!   临时文件与目标同目录,失败不会留下半份词库。
//!
//! 文本导入导出格式仍是词库的交换格式:手工备份、清空与迁移都走它。

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lueying_core::{SharedUser, UserDict};

/// 显式写盘与「清空/退出」的同步落盘不能同时写。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// v2 来源头:声明「本文件只含显式手工词条」。
///
/// 第一行是注释,旧解析器按坏行跳过;新解析器据此区分「自己写的显式快照」
/// 与「来源不明的旧档案」。**绝不**因为文件存在就静默重写。
pub(super) const PROFILE_HEADER: &str = "#lueying-user-tsv\tv2\tsource=explicit\n";

/// 上一次 [`load_profile`] 判定的档案来源。只含聚合数字,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum ProfileOrigin {
    /// 文件不存在。
    #[default]
    Missing,
    /// 带 v2 来源头的显式快照:直接按手工词条导入。
    ExplicitV2,
    /// 来源不明的旧档案:只读隔离,等用户显式迁移。
    LegacyIsolated {
        /// 进了隔离层的记录数。
        records: usize,
        /// 因来源账本满额而被拒收的记录数。
        rejected: usize,
    },
    /// 带 v2 头但正文损坏:整份拒收,绝不进 manual。
    Corrupt,
    /// 读取失败(权限/编码);按空词库继续,绝不覆盖原文件。
    Unreadable,
}

impl ProfileOrigin {
    /// 诊断用固定文本;不含任何正文。
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::ExplicitV2 => "explicit-v2",
            Self::LegacyIsolated { .. } => "legacy-isolated",
            Self::Corrupt => "corrupt",
            Self::Unreadable => "unreadable",
        }
    }

    /// 是否是只读隔离的旧档案。
    pub(super) const fn is_legacy_isolated(self) -> bool {
        matches!(self, Self::LegacyIsolated { .. })
    }

    /// 是否允许用显式快照覆盖这个来源。
    pub(super) const fn overwrite_allowed(self) -> bool {
        matches!(self, Self::Missing | Self::ExplicitV2)
    }
}

/// 一次加载的结果。
///
/// `manual` 只含显式手工词条;旧档案/损坏/读错时为空。运行期排名用的旧档案
/// 投影由兼容入口 [`load`] 另行读取,不混进这里的手工词条。
pub(super) struct LoadedProfile {
    /// 显式手工词库(旧档案/损坏/读错时为空)。
    pub manual: UserDict,
    /// 本次判定的来源。
    pub origin: ProfileOrigin,
    /// 是否允许覆盖目标文件。只有缺失或干净的 v2 显式快照为真。
    pub overwrite_allowed: bool,
}

/// 显式写盘失败的原因。只含聚合信息,不含词条正文。
#[derive(Debug)]
pub(super) enum SaveError {
    /// 目标文件读取/写入失败。
    Io(std::io::Error),
    /// 内存里仍有未迁移的旧档案。
    Quarantined(usize),
    /// 目标文件已存在且不是可覆盖的显式快照。
    SourceNotExplicit,
    /// 目标文件声明了 v2 头,但正文损坏。
    CorruptTarget,
}

impl fmt::Display for SaveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O 错误: {error}"),
            Self::Quarantined(records) => write!(formatter, "尚有 {records} 条隔离记录未迁移"),
            Self::SourceNotExplicit => formatter.write_str("目标文件来源不明/不是显式快照"),
            Self::CorruptTarget => formatter.write_str("目标显式快照正文损坏"),
        }
    }
}

impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for SaveError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<SaveError> for std::io::Error {
    fn from(error: SaveError) -> Self {
        match error {
            SaveError::Io(error) => error,
            other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
        }
    }
}

static LAST_ORIGIN: Mutex<ProfileOrigin> = Mutex::new(ProfileOrigin::Missing);

/// 最近一次加载判定的档案来源(诊断/测试用)。
pub(super) fn last_origin() -> ProfileOrigin {
    *LAST_ORIGIN.lock().unwrap_or_else(|p| p.into_inner())
}

fn note_origin(origin: ProfileOrigin) {
    *LAST_ORIGIN.lock().unwrap_or_else(|p| p.into_inner()) = origin;
}

/// 用户词库路径(`%LOCALAPPDATA%\lueying\user.tsv`),目录随之创建。
///
/// 只用于显式导入/导出边界与读取既有词库;创建目录本身不写任何词库内容。
pub(super) fn path() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let dir = base.join("lueying");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("user.tsv"))
}

/// 读取并按来源分类用户词库;任何错误都不进 manual、不授权覆盖。
///
/// 只有带 v2 来源头且**逐行可解析**的显式快照才按手工词条导入。无头旧档案
/// 进只读隔离投影;损坏/读错整份失败,原文件一个字节都不动。
pub(super) fn load_profile(path: &Path) -> LoadedProfile {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if let Some(body) = explicit_body(&text) {
                let mut manual = UserDict::new();
                let report = manual.import_explicit_snapshot(body);
                if report.is_clean() {
                    note_origin(ProfileOrigin::ExplicitV2);
                    println!("用户词库 ← {} (显式快照)", path.display());
                    LoadedProfile {
                        manual,
                        origin: ProfileOrigin::ExplicitV2,
                        overwrite_allowed: ProfileOrigin::ExplicitV2.overwrite_allowed(),
                    }
                } else {
                    // 损坏的显式快照不能半份进 manual;原件留给用户处理。
                    note_origin(ProfileOrigin::Corrupt);
                    println!(
                        "用户词库 {}:显式快照损坏({} 行无法解析);整份拒收,不覆盖",
                        path.display(),
                        report.skipped
                    );
                    LoadedProfile {
                        manual: UserDict::new(),
                        origin: ProfileOrigin::Corrupt,
                        overwrite_allowed: false,
                    }
                }
            } else {
                let mut quarantined = UserDict::new();
                let report = quarantined.import_legacy_quarantined(&text);
                let origin = ProfileOrigin::LegacyIsolated {
                    records: report.records,
                    rejected: report.rejected,
                };
                note_origin(origin);
                println!(
                    "用户词库 {}:{} (隔离 {} 条,拒收 {} 条);不自动重写,等用户显式迁移",
                    path.display(),
                    origin.as_str(),
                    report.records,
                    report.rejected
                );
                drop(quarantined);
                LoadedProfile {
                    manual: UserDict::new(),
                    origin,
                    overwrite_allowed: origin.overwrite_allowed(),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            note_origin(ProfileOrigin::Missing);
            LoadedProfile {
                manual: UserDict::new(),
                origin: ProfileOrigin::Missing,
                overwrite_allowed: ProfileOrigin::Missing.overwrite_allowed(),
            }
        }
        Err(error) => {
            note_origin(ProfileOrigin::Unreadable);
            println!("用户词库 {} 读取失败: {error}", path.display());
            LoadedProfile {
                manual: UserDict::new(),
                origin: ProfileOrigin::Unreadable,
                overwrite_allowed: false,
            }
        }
    }
}

/// 读入已有词库;文件缺失或损坏都从空开始。
///
/// 兼容旧调用方:返回可用于本轮排名的投影(显式快照是 manual,旧档案是
/// 隔离投影)。真正的文件边界请用 [`load_profile`] 读取来源与覆盖许可。
pub(super) fn load(path: &Path) -> UserDict {
    let profile = load_profile(path);
    if profile.origin.is_legacy_isolated() {
        // 旧档案只进隔离投影:重新读一次原文,供本轮排名使用。
        let mut projection = UserDict::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            projection.import_legacy_quarantined(&text);
        }
        return projection;
    }
    profile.manual
}

/// 文件第一行是否恰好是 v2 来源头;返回头之后的正文。
fn explicit_body(text: &str) -> Option<&str> {
    let header = PROFILE_HEADER.trim_end_matches('\n');
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    (first == header).then_some(rest)
}

/// 目标文件当前的来源类别。写入前必须重新判定,不能只信内存。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetSource {
    Missing,
    Explicit,
    Legacy,
    Corrupt,
}

fn target_source(path: &Path) -> Result<TargetSource, SaveError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let Some(body) = explicit_body(&text) else {
                return Ok(TargetSource::Legacy);
            };
            let mut probe = UserDict::new();
            let report = probe.import_explicit_snapshot(body);
            Ok(if report.is_clean() {
                TargetSource::Explicit
            } else {
                TargetSource::Corrupt
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(TargetSource::Missing),
        Err(error) => Err(SaveError::Io(error)),
    }
}

/// 可写 manual 的来源:共享词库或调用方自持的 manual 副本。
///
/// `save_manual` 接受两种形式,避免显式管理维护路径为了写盘而额外构造
/// `SharedUser`;读取始终在写锁内完成。
pub(super) trait ManualSource {
    fn with_manual<R>(&self, read: impl FnOnce(&UserDict) -> R) -> R;
}

impl ManualSource for SharedUser {
    fn with_manual<R>(&self, read: impl FnOnce(&UserDict) -> R) -> R {
        let dict = self.read().unwrap_or_else(|p| p.into_inner());
        read(&dict)
    }
}

impl ManualSource for UserDict {
    fn with_manual<R>(&self, read: impl FnOnce(&UserDict) -> R) -> R {
        read(self)
    }
}

/// 显式用户文件边界:立即整份写出(手工导入词库、显式迁移旧档案)。
///
/// 这是本模块**唯一**的写盘入口。自动学习/ACK 不会调用它,也没有任何后台
/// 线程会调用它;调用方必须能指出对应的用户动作。写出内容只含显式手工
/// 词条:`UserDict::export` 已经过滤掉自动证据与隔离的旧档案。
///
/// 写前会重新读取目标文件:只有缺失、干净的 v2 显式快照,或「用户已显式
/// 迁移完旧档案」的目标才允许覆盖。发现无头/损坏/读错一律返回错误并保留
/// 原文件字节。
pub(super) fn save_manual<S: ManualSource + ?Sized>(
    user: &S,
    path: &Path,
) -> Result<(), SaveError> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let source = target_source(path)?;
    let snapshot = user.with_manual(|dict| {
        let quarantined = dict.legacy_quarantined();
        if quarantined > 0 {
            return Err(SaveError::Quarantined(quarantined));
        }
        match source {
            TargetSource::Missing | TargetSource::Explicit => {}
            TargetSource::Legacy if dict.legacy_migration_allowed() => {}
            TargetSource::Legacy => return Err(SaveError::SourceNotExplicit),
            TargetSource::Corrupt => return Err(SaveError::CorruptTarget),
        }
        let text = dict.export();
        let mut snapshot = String::with_capacity(PROFILE_HEADER.len() + text.len());
        snapshot.push_str(PROFILE_HEADER);
        snapshot.push_str(&text);
        Ok(snapshot)
    })?;
    write(path, &snapshot)?;
    Ok(())
}

/// 兼容旧调用方:显式边界写盘,失败只打印聚合错误,不含正文。
pub(super) fn flush(user: &SharedUser, path: &Path) {
    if let Err(error) = save_manual(user, path) {
        println!("用户词库 {} 未写入: {error}", path.display());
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
    use std::sync::{Arc, Mutex as StdMutex, RwLock};

    /// 进程级来源判定是最近一次加载的全局状态;跨测试并行会互相覆盖,
    /// 所以凡是读 `last_origin` 的用例都串行执行。
    static ORIGIN_LOCK: StdMutex<()> = StdMutex::new(());

    fn origin_guard() -> std::sync::MutexGuard<'static, ()> {
        ORIGIN_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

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
            user.write().unwrap().learn(&format!("ni{round}"), "你");
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(!path.exists(), "自动学习绝不能触发后台明文 export/落盘");
        assert!(
            std::fs::read_dir(directory.path())
                .unwrap()
                .next()
                .is_none()
        );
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

    #[test]
    fn load_profile_is_the_explicit_source_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let missing = super::load_profile(&path);
        assert_eq!(missing.origin, ProfileOrigin::Missing);
        assert!(missing.overwrite_allowed);
        assert!(missing.manual.is_empty());

        let mut manual = UserDict::new();
        manual.learn("ni", "你");
        let user = shared(manual);
        super::save_manual(&user, &path).unwrap();
        let loaded = super::load_profile(&path);
        assert_eq!(loaded.origin, ProfileOrigin::ExplicitV2);
        assert!(loaded.overwrite_allowed);
        assert!(loaded.manual.export().contains("w\tni\t你\t"));
    }

    // ---- PKG-17 / R17D:来源分层与旧档案隔离 ----

    #[test]
    fn the_written_profile_carries_the_explicit_source_header() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let user = shared(UserDict::new());
        user.write().unwrap().learn("ni", "你");
        super::flush(&user, &path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(PROFILE_HEADER), "{text}");
        assert!(text.contains("w\tni\t你\t"), "{text}");

        // 读回来仍是显式来源,且内容逐字相等(只是判定了来源)。
        let reloaded = super::load(&path);
        assert_eq!(super::last_origin(), ProfileOrigin::ExplicitV2);
        assert!(reloaded.export().contains("w\tni\t你\t"));
    }

    #[test]
    fn auto_learning_never_reaches_the_plaintext_profile_even_on_explicit_exit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let user = shared(UserDict::new());
        {
            let mut dict = user.write().unwrap();
            // 显式手工词条:应当落盘。
            dict.learn("ni", "你");
            // 引擎自动确认的弱证据:只在内存投影里,绝不能落盘。
            dict.learn_action(&lueying_core::LearningAction::Learn {
                key: "zi".into(),
                word: "自动词甲".into(),
            });
            dict.mark_action_origin(
                &lueying_core::LearningAction::Learn {
                    key: "zi".into(),
                    word: "自动词甲".into(),
                },
                lueying_core::commit_intent::EntrySource::Auto,
            );
            // 内存投影仍然有它(排名不受影响)。
            assert!(dict.export_everything().contains("自动词甲"));
            assert!(!dict.export().contains("自动词甲"));
        }
        super::flush(&user, &path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("你"), "{text}");
        assert!(
            !text.contains("自动词甲"),
            "自动证据绝不能出现在明文 user.tsv:{text}"
        );
    }

    #[test]
    fn a_profile_without_the_source_header_is_isolated_not_rewritten() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let legacy = "w\tni\t你\t3\t1\t100\t0\nr\tnihao\t你好\t2\t1\t100\n";
        std::fs::write(&path, legacy).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let loaded = super::load_profile(&path);
        assert_eq!(
            loaded.origin,
            ProfileOrigin::LegacyIsolated {
                records: 2,
                rejected: 0
            }
        );
        assert!(!loaded.overwrite_allowed);
        assert!(loaded.manual.is_empty(), "无头档案不得进 manual");
        let user = super::load(&path);
        assert!(user.export().is_empty(), "隔离的旧档案不得出现在导出里");
        assert!(
            user.export_everything().contains("你"),
            "隔离不等于丢弃:内存投影仍可用于本次排名"
        );
        assert_eq!(user.legacy_quarantined(), 2);
        // 原文件一个字节都没动。
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn an_isolated_legacy_profile_is_never_rewritten_or_deleted() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let legacy = "w\tni\t你\t3\t1\t100\t0\n";
        std::fs::write(&path, legacy).unwrap();
        let user = shared(super::load(&path));
        assert!(user.read().unwrap().export().is_empty());

        // 没有迁移就拒绝任何重写:旧内容既不被静默改造,也不被静默删掉。
        super::flush(&user, &path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);

        // 用户显式迁移后才成为手工词条,之后才允许写显式快照。
        assert_eq!(user.write().unwrap().adopt_legacy_entries(), 1);
        assert!(user.read().unwrap().legacy_migration_allowed());
        super::save_manual(&user, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(PROFILE_HEADER), "{text}");
        assert!(text.contains("w\tni\t你\t3\t1\t100\t0"), "{text}");
    }

    #[test]
    fn a_corrupt_explicit_snapshot_enters_no_manual_and_is_never_overwritten() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let corrupt = format!("{PROFILE_HEADER}w\tni\t你\tx\t1\t100\t0\n");
        std::fs::write(&path, &corrupt).unwrap();

        let loaded = super::load_profile(&path);
        assert_eq!(loaded.origin, ProfileOrigin::Corrupt);
        assert!(!loaded.overwrite_allowed);
        assert!(loaded.manual.is_empty(), "损坏文件不得半份进 manual");
        assert!(super::load(&path).export_everything().is_empty());

        let mut fresh = UserDict::new();
        fresh.learn("ni", "你");
        let user = shared(fresh);
        assert!(matches!(
            super::save_manual(&user, &path),
            Err(SaveError::CorruptTarget)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
    }

    #[test]
    fn an_unreadable_profile_is_fail_closed_and_never_overwritten() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        std::fs::create_dir(&path).unwrap();

        let loaded = super::load_profile(&path);
        assert_eq!(loaded.origin, ProfileOrigin::Unreadable);
        assert!(!loaded.overwrite_allowed);
        assert!(loaded.manual.is_empty());
        assert!(super::load(&path).export_everything().is_empty());

        let user = shared(UserDict::new());
        assert!(matches!(
            super::save_manual(&user, &path),
            Err(SaveError::Io(_))
        ));
        assert!(path.is_dir(), "读错时原件必须保持原样");
    }

    #[test]
    fn save_manual_rechecks_the_target_source_after_loading() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        // 加载时文件不存在,内存认为可覆盖。
        let loaded = super::load_profile(&path);
        assert!(loaded.overwrite_allowed);

        // 写前目标被换成一份无头旧档案:必须以磁盘现状为准。
        let legacy = "w\tni\t你\t9\t1\t100\t0\n";
        std::fs::write(&path, legacy).unwrap();
        let mut manual = UserDict::new();
        manual.learn("ni", "你");
        let user = shared(manual);
        assert!(matches!(
            super::save_manual(&user, &path),
            Err(SaveError::SourceNotExplicit)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
    }

    #[test]
    fn a_4097_line_legacy_profile_fails_closed_without_learning_export_or_overwrite() {
        let _serial = origin_guard();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user.tsv");
        let mut legacy = String::new();
        for index in 0..4097 {
            legacy.push_str(&format!("w\tcap{index}\t容{index}\t1\t1\t100\t0\n"));
        }
        std::fs::write(&path, &legacy).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let loaded = super::load_profile(&path);
        assert_eq!(
            loaded.origin,
            ProfileOrigin::LegacyIsolated {
                records: 0,
                rejected: 4097
            },
            "超过账本上界的旧档案必须整份拒收"
        );
        assert!(!loaded.overwrite_allowed);
        assert!(loaded.manual.is_empty(), "失败时不得学习");
        assert!(loaded.manual.export().is_empty(), "失败时不得导出");
        assert!(super::load(&path).export_everything().is_empty());

        let user = shared(loaded.manual);
        assert!(matches!(
            super::save_manual(&user, &path),
            Err(SaveError::SourceNotExplicit)
        ));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "失败时原件一个字节都不动"
        );
    }
}
