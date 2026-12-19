//! 双槽原子持久化存储(规格 4.11)。
//!
//! 目录布局:
//!
//! ```text
//! <dir>/memory/
//!   memory.key.dpapi   Windows: DPAPI 封装的 32 字节主密钥 + 库标识
//!   invocation.budget  按密钥代持久化的调用额度预留账本(独立认证记录,
//!                      只有库身份、代次、额度与已纳入删除代,无个人正文)
//!   metadata           认证提交清单(无个人正文)
//!   snapshot.A
//!   snapshot.B
//!   tombstones
//!   range-quarantine.marker  受同锁/同身份/同刷写保护的隔离标记
//!   memory.lock        跨会话排他写锁(空文件)
//! ```
//!
//! * 单写者:所有写入都走 `&mut MemoryStore`;进程内也没有后台并发改写。
//! * 跨会话排他:每次加载/提交都在规范库目录上取 `memory.lock` 的独占锁,
//!   失锁即拒绝写盘,绝不靠「先 `is_file` 再 `persist`」猜。锁从读取当前
//!   提交代次一直持有到最终提交复核,并在锁内重读代号比较。
//! * 原子替换:先写同目录独立临时文件并 `sync_all`,再按平台语义原子替换
//!   (Windows `ReplaceFileW`/`MoveFileExW` + `FlushFileBuffers`;Unix
//!   `rename` + 目录 `sync_all`,失败绝不吞掉);随后按长度回读校验,并在
//!   Windows 上做句柄级对象身份/父链稳定性核验。临时文件与正式文件里都
//!   只有封装后的字节。
//! * 双槽切换:每次保存写入**非当前槽**,再原子切换认证提交清单;上一份
//!   完好快照始终保留。
//! * 崩溃恢复:加载时先验证认证提交清单,再逐槽核对长度与 SHA-256;主槽
//!   损坏回退另一完好槽位,并把独立的 `tombstones` 合并进状态。真正「墓碑
//!   优先」的派生重建由调用方走
//!   [`lueying_memory::consolidate::Consolidator::restore`]。
//! * **Fail-Closed**:受保护密钥缺失/损坏、认证加密不可用、删除基线无法
//!   证明(墓碑缺失/被回滚)、清单损坏或双槽都无法解码时,存储在本进程内
//!   锁存为只读;后续 [`MemoryStore::save`] 一律拒绝,绝不用空状态覆盖旧库。
//!
//! # 认证信封
//!
//! 快照、墓碑与提交清单等正文/元数据落盘负载走同一份固定信封(平台无关
//! 的线格式);**调用额度账本不走这个正文 GCM 信封**,它使用独立的版本化
//! 认证记录(Windows 上用独立熵的 DPAPI),详见下文额度账本说明。
//!
//! ```text
//! magic[8] version:u16 scope:u8 nonce_len:u8 plaintext_len:u32
//! binding_len:u16 reserved:u16 binding[64] nonce[12] ciphertext tag[16]
//! ```
//!
//! 魔数、版本、用途、长度、绑定上下文与 nonce 全部进入 AAD,由认证加密
//! 一并保护。绑定上下文把以下字段钉进认证头:
//!
//! * `store_id`:库随机标识(跨库重放被拒);
//! * `key_generation`:主密钥代次(换钥后旧密文不可用);
//! * `artifact_kind`:快照 / 墓碑 / 提交清单(跨用途重放被拒;账本不使用
//!   正文信封,由独立记录绑定库身份与代次);
//! * `slot_id`:A/B 槽(跨槽重放被拒);
//! * `commit_generation`:提交代次(配合清单的槽摘要阻断跨代回滚);
//! * `nonce_counter`:历史字段名;值是**调用额度预留序号**,不是 nonce 值。
//!
//! Windows 上认证加密是 CNG `BCryptEncrypt`/`BCryptDecrypt` 的 AES-256-GCM,
//! 每次 `seal` 都用 `BCryptGenRandom` **独立生成 96-bit 随机 nonce**;本模块
//! 不承诺、也不实现任何「单调 nonce」或可回滚计数器作 GCM IV 的方案。
//! 标签长度固定 128-bit(`BCRYPT_AUTH_TAG_LENGTH` 只按只读范围结构校验,
//! 绝不回写)。
//! 主密钥由当前用户的 DPAPI(`CryptProtectData`,禁用 UI)封装,密钥文件用
//! `create-only` 原子创建,并以仅「当前用户 SID + SYSTEM」可访问的受保护
//! DACL 落盘。
//!
//! # 认证提交清单与删除高水位
//!
//! `metadata` 不再是无认证的 FNV 结构,而是一份经 AEAD 封装、绑定
//! `store_id`/`key_generation`/`commit_generation` 的提交清单:它钉住当前
//! 主槽、备槽的修订号、认证代次、密文长度与 SHA-256 摘要,以及墓碑的
//! 长度、摘要、代次与删除高水位。
//!
//! 提交顺序严格固定:
//!
//! 1. 先用独立记录耐久发布 `reserved + 3` 账本预留,并在锁内回读复核;
//! 2. 再落盘并 `sync_all` 单调删除墓碑日志;
//! 3. 再落盘并 `sync_all` 快照槽;
//! 4. 原子切换并 `sync_all` 认证提交清单;
//! 5. 最后把已确认提交代与已纳入删除代写回独立账本。
//!
//! 第 1 步在任何正文封装之前完成;失败、崩溃与中断都已计耗,绝不退款。
//! 三次正文封装正好对应预留的 3 次调用;第 5 步的账本提交标记不消耗正文
//! 调用。第 5 步之前崩溃时清单可以比账本水位新一代,加载会按「清单 ≥
//! 已确认水位」安全接受;账本水位/删除代比清单新则只可能是回滚,直接
//! 隔离并要求换钥。首次建库时先发布已认证零账,再启用生产密钥。
//! 每次成功写盘只在全部必需刷写与身份核验成功后签发
//! [`DurabilityAckLevel::PowerLossVerified`];任何必需步骤失败都返回错误,
//! 绝不签发 [`DurabilityAckLevel::ProcessCrashSafe`] 或
//! [`DurabilityAckLevel::MemoryOnlyUnverified`] 冒充掉电耐久。
//!
//! 只要目录里存在**任何库证据**(认证清单、任一槽、墓碑或旧版元文件;单独
//! 一份还没配上任何提交的主密钥不算),而认证清单缺失/损坏、墓碑缺失/被
//! 回滚、额度账本缺失/损坏/回滚,或无法证明最新删除高水位下界,
//! 立即进入隔离拒暴露且锁定禁写:绝不默认空墓碑,绝不回退到可能含已删词
//! 的旧槽,绝不用空库覆盖旧库。
//!
//! # 明确边界
//!
//! 本模块没有目录外可信单调锚。调用额度账本、隔离标记与认证清单只能证明**目录内**
//! 的连续性与中断顺序;把**整个目录(含 DPAPI 密钥文件与额度账本)一起**
//! 离线回滚到更早的一致快照,不是仅靠 AEAD/本地账本就能识别的攻击;要防
//! 它需要目录外的单调计数器/可信硬件锚,本文不虚构该能力。跨会话排他锁
//! 只保证同一时刻只有一个进程提交,不提供跨目录的全局新鲜性。
//!
//! 旧版(v1)明文 `metadata` 与 v1 信封不会被静默迁移或覆盖:加载时按
//! 「证据存在但清单不可认证」隔离,由显式的迁移流程验证、加密并重开对比
//! 后再由用户确认处置遗留副本。

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use lueying_memory::consolidate::{ConsolidatorState, Tombstones};
use lueying_memory::event::MemoryRevision;
use lueying_memory::snapshot::{self, SnapshotError};

/// 认证提交清单文件名(沿用历史文件名 `metadata`)。
pub const METADATA_FILE: &str = "metadata";
/// 快照 A 文件名。
pub const SNAPSHOT_A_FILE: &str = "snapshot.A";
/// 快照 B 文件名。
pub const SNAPSHOT_B_FILE: &str = "snapshot.B";
/// 独立墓碑文件名。
pub const TOMBSTONES_FILE: &str = "tombstones";
/// Windows 主密钥文件名(DPAPI 封装)。
pub const KEY_FILE: &str = "memory.key.dpapi";
/// 跨会话排他写锁文件名。文件本身为空,只承载 OS 文件锁。
pub const LOCK_FILE: &str = "memory.lock";
/// 按密钥代持久化的调用额度预留账本文件名。
///
/// 账本只含库标识、密钥代、额度上限、已预留序号、已确认提交代与已纳入
/// 删除代,不含任何个人正文或密钥字节。每次提交必须在加密封装之前先把它
/// 耐久落盘。
pub const BUDGET_FILE: &str = "invocation.budget";
/// 隔离标记文件名。
///
/// 与个人记忆服务使用的 `range-quarantine.marker` 同名:标记只回答
/// 「上次是否有无法证明的隔离」,不含任何个人正文;读写必须与库文件使用
/// 同一把跨会话锁、同一库身份与同等级刷写。
pub const ISOLATION_MARKER_FILE: &str = "range-quarantine.marker";
/// 隔离标记文件名的兼容别名。
pub const QUARANTINE_MARKER_FILE: &str = ISOLATION_MARKER_FILE;

const MANIFEST_MAGIC: [u8; 8] = *b"LYMEMMF3";
const MANIFEST_VERSION: u16 = 3;
/// 提交清单密文硬上限:超过它一定是坏文件或攻击。
const MANIFEST_MAX_BYTES: usize = 4096;

/// 版本化独立额度账本记录魔数。
///
/// 这是**账本自己的**版本化记录,不是正文 GCM 信封;Windows 生产路径用
/// 现有 DPAPI 独立封装,正文 GCM 不参与账本认证。
pub const BUDGET_MAGIC: [u8; 8] = *b"LYLEDG03";
/// 独立额度账本记录版本。
pub const BUDGET_VERSION: u16 = 3;
/// 额度账本文件硬上限:固定长度的小文件。
const BUDGET_MAX_BYTES: usize = 4096;
/// 账本记录在外层独立封装中的魔数。
const LEDGER_WRAP_MAGIC: [u8; 8] = *b"LYLEDGW3";
/// 账本外层独立封装版本。
const LEDGER_WRAP_VERSION: u16 = 3;
/// 默认独立封装:版本化记录 + SHA-256 完整性标签(无正文 GCM)。
const LEDGER_KIND_CHECKSUM: u8 = 1;
/// Windows 独立封装:DPAPI(独立熵)包住版本化记录。
const LEDGER_KIND_DPAPI: u8 = 2;
/// 账本外层封装固定头长度。
const LEDGER_WRAP_HEADER: usize = 8 + 2 + 1 + 1 + 4;
/// 账本外层封装完整性标签长度。
const LEDGER_WRAP_TAG: usize = 32;
/// DPAPI 账本熵:与主密钥文件不同域,密文不可互换。
#[cfg_attr(not(windows), allow(dead_code))]
const LEDGER_ENTROPY: &[u8] = b"lueying.personal.memory.ledger.v1";

/// 隔离标记记录魔数。
const ISOLATION_MARKER_MAGIC: [u8; 8] = *b"LYQMRK03";
/// 隔离标记记录版本。
const ISOLATION_MARKER_VERSION: u16 = 3;
/// 隔离标记硬上限。
const ISOLATION_MARKER_MAX_BYTES: usize = 4096;
/// 兼容旧服务写入的固定文本标记(不含身份,只作 legacy 识别)。
const LEGACY_ISOLATION_MARKER_BODY: &[u8] = b"range-invalidation-quarantined\n";

/// 认证信封魔数。
pub const ENVELOPE_MAGIC: [u8; 8] = *b"LYSAEAD2";
/// 认证信封版本。任何不匹配都直接拒绝,不做降级解析。
pub const ENVELOPE_VERSION: u16 = 2;
/// AES-GCM 与测试替身共用 96-bit nonce。
pub const ENVELOPE_NONCE_LEN: usize = 12;
/// GCM 认证标签长度。
pub const ENVELOPE_TAG_LEN: usize = 16;
/// 绑定上下文长度。
pub const ENVELOPE_BINDING_LEN: usize = 64;
/// 信封固定头(不含绑定上下文与 nonce)。
const ENVELOPE_HEADER_LEN: usize = 20;
/// 信封前缀(固定头 + 绑定上下文 + nonce),也是 AAD 的长度。
const ENVELOPE_PREFIX_LEN: usize = ENVELOPE_HEADER_LEN + ENVELOPE_BINDING_LEN + ENVELOPE_NONCE_LEN;
/// 单份负载的硬上限:超过它一定是坏文件或攻击,绝不尝试分配。
const ENVELOPE_MAX_PAYLOAD: usize = 64 * 1024 * 1024;
/// 单份密文的硬上限(负载上限 + 信封开销)。
const ENVELOPE_MAX_SEALED: usize = ENVELOPE_MAX_PAYLOAD + ENVELOPE_PREFIX_LEN + ENVELOPE_TAG_LEN;

/// 库随机标识长度(16 字节)。
const STORE_ID_LEN: usize = 16;
/// SHA-256 摘要长度。
const DIGEST_LEN: usize = 32;
/// 主密钥长度(Windows DPAPI 密钥文件)。
#[cfg(windows)]
const KEY_LEN: usize = 32;
/// 密钥文件硬上限(Windows DPAPI 密钥文件)。
#[cfg(windows)]
const KEY_FILE_MAX_BYTES: usize = 64 * 1024;

/// 每个密钥代的默认调用额度上限。
///
/// 这是**调用次数**预算,不是 nonce 计数器:NIST SP 800-38D 的 `2^32`
/// 随机 nonce 碰撞界之前留 16 倍余量。额度在加密封装之前耐久预留,
/// 失败、中断和进程崩溃都已计耗;到限即锁定并要求换钥。
pub const INVOCATION_BUDGET_LIMIT: u64 = 1 << 28;
/// 一次提交要预留的正文认证调用数:墓碑 + 快照 + 清单。
///
/// 额度账本使用独立记录/DPAPI 认证,不消耗正文 GCM 调用;提交标记更新
/// 也不再消耗正文调用。因此每次提交只预留 **3** 次正文封装,并在任何
/// 正文封装之前把 `reserved + 3` 原子刷写、回读复核。
pub const INVOCATIONS_PER_COMMIT: u64 = 3;

/// 存储锁存原因:一旦命中,本进程内不再写盘。
const BLOCK_NONE: u8 = 0;
const BLOCK_PROTECTION: u8 = 1;
const BLOCK_EVIDENCE: u8 = 2;
const BLOCK_BUDGET: u8 = 3;

/// 快照槽位。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    /// 另一个槽位。
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// 对应快照文件名。
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::A => SNAPSHOT_A_FILE,
            Self::B => SNAPSHOT_B_FILE,
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::A),
            1 => Some(Self::B),
            _ => None,
        }
    }

    const fn index(self) -> usize {
        self.code() as usize
    }
}

/// 存储层错误。只表达类别,不含原文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreError {
    /// 文件系统读写失败。
    Io,
    /// 负载保护不可用或认证失败(密钥缺失/损坏、DPAPI/CNG 失败、标签不符)。
    Protection,
    /// 解码失败;存储层只关心「不可用」。
    Decode,
    /// 没有配置存储。
    NoStore,
    /// 存储已被 fail-safe 关闭(墓碑/双槽损坏、证据不可信、陈旧写入)。
    Disabled,
    /// 另一个会话持有排他写锁;本次拒绝写盘。
    Locked,
    /// 调用额度耗尽,或额度账本缺失/损坏/回滚;必须换钥后才能继续写入。
    ///
    /// 这不是临时 I/O 错误:本地无法证明剩余额度,因此拒绝一切新封装。
    KeyRotationRequired,
}

impl StoreError {
    /// 是否属于「保护层不可用或必须换钥」。调用方据此暴露清晰的诊断状态。
    pub const fn is_protection(self) -> bool {
        matches!(self, Self::Protection | Self::KeyRotationRequired)
    }
}

/// 一次成功写盘之后可以诚实签发的耐久 ACK 等级。
///
/// 调用方不得把 [`Self::ProcessCrashSafe`] 当成掉电耐久,也不得把
/// [`Self::MemoryOnlyUnverified`] 当成已落盘。只有所有必需的文件刷写、
/// 原子替换、Windows 句柄级身份核验与目录刷写都成功时,才签发
/// [`Self::PowerLossVerified`]。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum DurabilityAckLevel {
    /// 只在内存中,未证明任何持久化。绝不作为 `save` 的成功 ACK。
    #[default]
    MemoryOnlyUnverified,
    /// 文件内容与原子替换已完成并刷写,可承受进程崩溃;但目录项/卷级掉电
    /// 顺序未被本机证明。
    ProcessCrashSafe,
    /// 文件、原子替换、句柄级身份核验与父目录刷写全部成功;本机可签发
    /// 掉电耐久 ACK。
    PowerLossVerified,
}

impl DurabilityAckLevel {
    /// 是否可承受掉电。
    pub const fn is_power_loss_verified(self) -> bool {
        matches!(self, Self::PowerLossVerified)
    }

    /// 是否至少可承受进程崩溃。
    pub const fn is_process_crash_safe(self) -> bool {
        matches!(self, Self::ProcessCrashSafe | Self::PowerLossVerified)
    }
}

/// 本地抗回滚边界。
///
/// 额度账本、认证清单与双槽能识别目录内的中断、回滚和代次漂移;但把整
/// 个目录(含密钥与账本)一起离线回滚到更早的一致快照,必须依赖目录外
/// 可信单调锚。报告结构显式带出这一边界,不虚构本地自证。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LocalRollbackBoundary {
    /// 整目录一致回滚需要目录外可信单调锚(或可信硬件)才能检测。
    #[default]
    WholeDirectoryRollbackRequiresExternalAnchor,
}

/// 本模块能诚实声明的本地抗回滚边界常量。
pub const LOCAL_ROLLBACK_BOUNDARY: LocalRollbackBoundary =
    LocalRollbackBoundary::WholeDirectoryRollbackRequiresExternalAnchor;

impl From<SnapshotError> for StoreError {
    fn from(_: SnapshotError) -> Self {
        Self::Decode
    }
}

/// 认证信封覆盖的用途作用域。
///
/// 同一个主密钥下,快照、墓碑与提交清单的密文不能互换:作用域进 AAD,
/// 换文件即认证失败。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtectionScope {
    /// `snapshot.A` / `snapshot.B`。
    Snapshot,
    /// `tombstones`。
    Tombstones,
    /// 认证提交清单(`metadata`)。
    Manifest,
    /// 调用额度预留账本(`invocation.budget`)。
    Budget,
}

impl ProtectionScope {
    const fn code(self) -> u8 {
        match self {
            Self::Snapshot => 1,
            Self::Tombstones => 2,
            Self::Manifest => 3,
            Self::Budget => 4,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Snapshot),
            2 => Some(Self::Tombstones),
            3 => Some(Self::Manifest),
            4 => Some(Self::Budget),
            _ => None,
        }
    }
}

/// 主密钥与库的绑定关系(Windows 由 DPAPI 密钥文件提供)。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyBinding {
    /// 库随机标识。
    pub store_id: [u8; STORE_ID_LEN],
    /// 主密钥代次。
    pub key_generation: u64,
}

/// 一次封装/解封的认证上下文。
///
/// 全部字段都进入信封 AAD,任何一项被改动都会让认证标签失效。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EnvelopeContext {
    /// 库随机标识(16 字节)。
    pub store_id: [u8; STORE_ID_LEN],
    /// 主密钥代次。
    pub key_generation: u64,
    /// 提交代次。
    pub commit_generation: u64,
    /// 历史字段名。值是本次认证头绑定的**调用额度预留序号**,不是
    /// nonce 本身;nonce 每次由 `BCryptGenRandom` 独立随机生成。
    pub nonce_counter: u64,
    /// 工件用途。
    pub scope: ProtectionScope,
    /// 槽位;墓碑与提交清单为 `None`。
    pub slot: Option<Slot>,
}

impl EnvelopeContext {
    /// 不带库绑定的上下文:只用于信封自检与旧接口。
    const fn unbound(scope: ProtectionScope) -> Self {
        Self {
            store_id: [0u8; STORE_ID_LEN],
            key_generation: 0,
            commit_generation: 0,
            nonce_counter: 0,
            scope,
            slot: None,
        }
    }

    fn encode_binding(self) -> [u8; ENVELOPE_BINDING_LEN] {
        let mut binding = [0u8; ENVELOPE_BINDING_LEN];
        binding[0..16].copy_from_slice(&self.store_id);
        binding[16..24].copy_from_slice(&self.key_generation.to_le_bytes());
        binding[24..32].copy_from_slice(&self.commit_generation.to_le_bytes());
        binding[32..40].copy_from_slice(&self.nonce_counter.to_le_bytes());
        binding[40] = self.scope.code();
        binding[41] = match self.slot {
            Some(slot) => slot.code(),
            None => 0xff,
        };
        binding
    }

    fn decode_binding(binding: &[u8]) -> Result<Self, StoreError> {
        if binding.len() != ENVELOPE_BINDING_LEN || binding[42..].iter().any(|&byte| byte != 0) {
            return Err(StoreError::Protection);
        }
        let mut store_id = [0u8; STORE_ID_LEN];
        store_id.copy_from_slice(&binding[0..16]);
        let scope = ProtectionScope::from_code(binding[40]).ok_or(StoreError::Protection)?;
        let slot = match binding[41] {
            0 => Some(Slot::A),
            1 => Some(Slot::B),
            0xff => None,
            _ => return Err(StoreError::Protection),
        };
        Ok(Self {
            store_id,
            key_generation: u64::from_le_bytes(
                binding[16..24]
                    .try_into()
                    .map_err(|_| StoreError::Protection)?,
            ),
            commit_generation: u64::from_le_bytes(
                binding[24..32]
                    .try_into()
                    .map_err(|_| StoreError::Protection)?,
            ),
            nonce_counter: u64::from_le_bytes(
                binding[32..40]
                    .try_into()
                    .map_err(|_| StoreError::Protection)?,
            ),
            scope,
            slot,
        })
    }
}

/// 解封前对认证头的期望。
///
/// `None` 表示「本次读取还不能钉死该字段」,由调用方在读出头之后自行核对
/// 跨文件一致性;身份一旦确定就必须按 `Some` 钉死。
#[derive(Clone, Copy, Debug)]
pub struct EnvelopeExpectation {
    /// 期望的库标识。
    pub store_id: Option<[u8; STORE_ID_LEN]>,
    /// 期望的主密钥代次。
    pub key_generation: Option<u64>,
    /// 期望的用途。
    pub scope: ProtectionScope,
    /// 期望的槽位;`None` 表示该工件必须不带槽位。
    pub slot: Option<Slot>,
}

impl EnvelopeExpectation {
    /// 按用途构造不带钉死身份的期望。
    const fn scoped(scope: ProtectionScope) -> Self {
        Self {
            store_id: None,
            key_generation: None,
            scope,
            slot: None,
        }
    }
}

/// 解封结果:明文 + 经过认证的上下文。
pub struct BoundPlaintext {
    /// 解密后的明文负载。
    pub payload: Vec<u8>,
    /// 从认证头读出的上下文(默认实现按期望回填)。
    pub context: EnvelopeContext,
    /// 上下文是否真的经过认证。默认(测试替身)实现返回 `false`,
    /// 存储层据此跳过只有真实信封才能保证的代次/计数校验。
    pub authenticated: bool,
}

impl BoundPlaintext {
    /// 立即擦除明文负载。调用方在解码/拷贝完成后必须调用。
    pub fn zeroize_payload(&mut self) {
        zeroize(&mut self.payload);
    }
}

/// 负载保护钩子。
///
/// 生产环境在 Windows 上必须使用 [`DpapiProtector`];`IdentityProtector`
/// 只用于非 Windows 与单元测试,不提供机密性。调用方不得把它当成生产保护。
pub trait PayloadProtector: Send + Sync {
    /// 封装待落盘字节(默认按快照作用域)。
    fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError>;
    /// 解开落盘字节(默认按快照作用域)。
    fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError>;

    /// 按用途作用域封装。老实现可以只实现 [`Self::seal`]。
    fn seal_scoped(&self, _scope: ProtectionScope, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        self.seal(payload)
    }

    /// 按用途作用域解开。老实现可以只实现 [`Self::open`]。
    fn open_scoped(&self, _scope: ProtectionScope, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        self.open(payload)
    }

    /// 预检:密钥/后端不可用时必须在读写前明确失败。
    ///
    /// 默认实现对无状态保护器恒成功;DPAPI 保护器在这里加载(或确认缺失)
    /// 主密钥,并跑一次真实的 `seal → open` 加篡改必拒自检。
    fn preflight(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// 带认证上下文封装。
    ///
    /// 默认实现忽略绑定:只有非 Windows 与测试替身会走到这里;信封保护器
    /// 与 DPAPI 保护器都会覆盖它,把上下文写进认证头。
    fn seal_bound(&self, ctx: &EnvelopeContext, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        self.seal_scoped(ctx.scope, payload)
    }

    /// 带认证上下文解封。
    fn open_bound(
        &self,
        expected: &EnvelopeExpectation,
        payload: &[u8],
    ) -> Result<BoundPlaintext, StoreError> {
        let bytes = self.open_scoped(expected.scope, payload)?;
        Ok(BoundPlaintext {
            payload: bytes,
            context: EnvelopeContext {
                store_id: expected.store_id.unwrap_or([0u8; STORE_ID_LEN]),
                key_generation: expected.key_generation.unwrap_or(0),
                commit_generation: 0,
                nonce_counter: 0,
                scope: expected.scope,
                slot: expected.slot,
            },
            authenticated: false,
        })
    }

    /// 首次建库时创建(或采纳已存在的)主密钥,返回真实绑定。
    ///
    /// 无状态保护器直接把提议绑定原样返回。
    fn initialize_key(
        &self,
        store_id: [u8; STORE_ID_LEN],
        key_generation: u64,
    ) -> Result<KeyBinding, StoreError> {
        Ok(KeyBinding {
            store_id,
            key_generation,
        })
    }

    /// 已落盘主密钥的库绑定;无状态保护器返回 `None`。
    fn key_binding(&self) -> Result<Option<KeyBinding>, StoreError> {
        Ok(None)
    }

    /// 该保护器是否必须有一份落盘主密钥(Windows DPAPI 为真)。
    ///
    /// 为真时「有库证据却没有密钥」是保护层故障,而不是清单损坏。
    fn key_required(&self) -> bool {
        false
    }

    /// 独立封装额度账本记录。
    ///
    /// **绝不**走正文 GCM 信封:默认实现只加版本化记录外层完整性标签;
    /// Windows DPAPI 保护器用独立熵的 DPAPI 覆盖它。账本因此不消耗正文
    /// 调用额度,也不会被快照/墓碑/清单的密钥域混用。
    fn seal_ledger(&self, record: &[u8]) -> Result<Vec<u8>, StoreError> {
        ledger_wrap(LEDGER_KIND_CHECKSUM, record)
    }

    /// 独立解封额度账本记录。
    fn open_ledger(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        ledger_unwrap(payload, LEDGER_KIND_CHECKSUM)
    }
}

/// 恒等封装:非 Windows 与单测的占位实现,不加密。
///
/// Windows 生产构建不编译这个类型,也不暴露 `with_protector`,
/// 因此不存在「误注入明文保护器」的生产路径。
#[cfg(any(test, not(windows)))]
#[derive(Clone, Copy, Debug, Default)]
pub struct IdentityProtector;

#[cfg(any(test, not(windows)))]
impl PayloadProtector for IdentityProtector {
    fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        Ok(payload.to_vec())
    }

    fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        Ok(payload.to_vec())
    }
}

/// 认证加密原语。Windows 生产实现是 CNG AES-256-GCM;测试用确定性替身
/// 只验证信封/篡改拒绝逻辑,不提供任何密码学强度。
pub trait AeadCipher {
    /// 生成唯一的 96-bit nonce。
    fn random_nonce(&self, nonce: &mut [u8]) -> Result<(), StoreError>;
    /// 认证加密:返回 `(ciphertext, tag)`。
    fn seal(
        &self,
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>), StoreError>;
    /// 认证解密;标签不符必须返回 [`StoreError::Protection`]。
    fn open(
        &self,
        nonce: &[u8],
        aad: &[u8],
        ciphertext: &[u8],
        tag: &[u8],
    ) -> Result<Vec<u8>, StoreError>;
}

/// 固定认证信封 + 可替换认证加密原语。
///
/// 信封层是平台无关的线格式;Linux 单测与 Windows 生产共用同一份解析,
/// 因而「改版本号/截断/换作用域/换槽/换库必须拒绝」在所有平台都是同一套
/// 行为。
pub struct EnvelopeProtector<C> {
    cipher: C,
}

impl<C> EnvelopeProtector<C> {
    /// 用给定加密原语构造信封保护器。
    pub const fn new(cipher: C) -> Self {
        Self { cipher }
    }
}

impl<C: AeadCipher + Send + Sync> PayloadProtector for EnvelopeProtector<C> {
    fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        self.seal_scoped(ProtectionScope::Snapshot, payload)
    }

    fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        self.open_scoped(ProtectionScope::Snapshot, payload)
    }

    fn seal_scoped(&self, scope: ProtectionScope, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        envelope_seal(&self.cipher, &EnvelopeContext::unbound(scope), payload)
    }

    fn open_scoped(&self, scope: ProtectionScope, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        envelope_open(&self.cipher, &EnvelopeExpectation::scoped(scope), payload)
            .map(|bound| bound.payload)
    }

    fn seal_bound(&self, ctx: &EnvelopeContext, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
        envelope_seal(&self.cipher, ctx, payload)
    }

    fn open_bound(
        &self,
        expected: &EnvelopeExpectation,
        payload: &[u8],
    ) -> Result<BoundPlaintext, StoreError> {
        envelope_open(&self.cipher, expected, payload)
    }
}

fn envelope_seal<C: AeadCipher>(
    cipher: &C,
    ctx: &EnvelopeContext,
    payload: &[u8],
) -> Result<Vec<u8>, StoreError> {
    if payload.len() > ENVELOPE_MAX_PAYLOAD {
        return Err(StoreError::Protection);
    }
    let plaintext_len = u32::try_from(payload.len()).map_err(|_| StoreError::Protection)?;
    let mut nonce = [0u8; ENVELOPE_NONCE_LEN];
    cipher.random_nonce(&mut nonce)?;

    let mut out = Vec::with_capacity(ENVELOPE_PREFIX_LEN + payload.len() + ENVELOPE_TAG_LEN);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
    out.push(ctx.scope.code());
    out.push(ENVELOPE_NONCE_LEN as u8);
    out.extend_from_slice(&plaintext_len.to_le_bytes());
    out.extend_from_slice(&(ENVELOPE_BINDING_LEN as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&ctx.encode_binding());
    out.extend_from_slice(&nonce);

    // AAD 覆盖魔数、版本、用途、长度、绑定上下文与 nonce:换文件/改版本/
    // 换槽/换库/跨代重放都会让标签失效。长度本身也在 AAD 里,截断与拼接
    // 同样被拒。
    let aad = out.clone();
    let (ciphertext, tag) = cipher.seal(&nonce, &aad, payload)?;
    if tag.len() != ENVELOPE_TAG_LEN || ciphertext.len() != payload.len() {
        return Err(StoreError::Protection);
    }
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(&tag);
    Ok(out)
}

fn envelope_open<C: AeadCipher>(
    cipher: &C,
    expected: &EnvelopeExpectation,
    payload: &[u8],
) -> Result<BoundPlaintext, StoreError> {
    if payload.len() < ENVELOPE_PREFIX_LEN + ENVELOPE_TAG_LEN {
        return Err(StoreError::Protection);
    }
    if payload[..8] != ENVELOPE_MAGIC {
        return Err(StoreError::Protection);
    }
    if u16::from_le_bytes([payload[8], payload[9]]) != ENVELOPE_VERSION {
        return Err(StoreError::Protection);
    }
    if payload[10] != expected.scope.code() {
        return Err(StoreError::Protection);
    }
    if payload[11] as usize != ENVELOPE_NONCE_LEN {
        return Err(StoreError::Protection);
    }
    let plaintext_len = u32::from_le_bytes(
        payload[12..16]
            .try_into()
            .map_err(|_| StoreError::Protection)?,
    ) as usize;
    if plaintext_len > ENVELOPE_MAX_PAYLOAD {
        return Err(StoreError::Protection);
    }
    let binding_len = u16::from_le_bytes(
        payload[16..18]
            .try_into()
            .map_err(|_| StoreError::Protection)?,
    ) as usize;
    if binding_len != ENVELOPE_BINDING_LEN {
        return Err(StoreError::Protection);
    }
    if u16::from_le_bytes([payload[18], payload[19]]) != 0 {
        return Err(StoreError::Protection);
    }
    let expected_len = ENVELOPE_PREFIX_LEN
        .checked_add(plaintext_len)
        .and_then(|value| value.checked_add(ENVELOPE_TAG_LEN))
        .ok_or(StoreError::Protection)?;
    if payload.len() != expected_len {
        return Err(StoreError::Protection);
    }
    let binding_start = ENVELOPE_HEADER_LEN;
    let binding_end = binding_start + ENVELOPE_BINDING_LEN;
    let context = EnvelopeContext::decode_binding(&payload[binding_start..binding_end])?;
    if context.scope != expected.scope {
        return Err(StoreError::Protection);
    }
    if let Some(store_id) = expected.store_id
        && context.store_id != store_id
    {
        return Err(StoreError::Protection);
    }
    if let Some(generation) = expected.key_generation
        && context.key_generation != generation
    {
        return Err(StoreError::Protection);
    }
    match (expected.slot, context.slot) {
        (Some(expected_slot), Some(actual)) if expected_slot == actual => {}
        (None, None) => {}
        _ => return Err(StoreError::Protection),
    }

    let ciphertext_start = ENVELOPE_PREFIX_LEN;
    let ciphertext_end = ciphertext_start + plaintext_len;
    let plaintext = cipher.open(
        &payload[binding_end..ciphertext_start],
        &payload[..ciphertext_start],
        &payload[ciphertext_start..ciphertext_end],
        &payload[ciphertext_end..],
    )?;
    if plaintext.len() != plaintext_len {
        return Err(StoreError::Protection);
    }
    Ok(BoundPlaintext {
        payload: plaintext,
        context,
        authenticated: true,
    })
}

/// 独立额度账本外层封装:魔数/版本/种类/长度 + 载荷 + SHA-256 完整性标签。
///
/// 这只是**账本自己的**记录封装;Windows 生产路径会在里面再套一层独立熵
/// 的 DPAPI。正文 GCM 信封(`ENVELOPE_MAGIC`)与这里完全无关。
fn ledger_wrap(kind: u8, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
    if !matches!(kind, LEDGER_KIND_CHECKSUM | LEDGER_KIND_DPAPI) {
        return Err(StoreError::Protection);
    }
    let max_payload = BUDGET_MAX_BYTES
        .checked_sub(LEDGER_WRAP_HEADER + LEDGER_WRAP_TAG)
        .ok_or(StoreError::Protection)?;
    if payload.len() > max_payload {
        return Err(StoreError::Protection);
    }
    let mut out = Vec::with_capacity(LEDGER_WRAP_HEADER + payload.len() + LEDGER_WRAP_TAG);
    out.extend_from_slice(&LEDGER_WRAP_MAGIC);
    out.extend_from_slice(&LEDGER_WRAP_VERSION.to_le_bytes());
    out.push(kind);
    out.push(0);
    out.extend_from_slice(
        &u32::try_from(payload.len())
            .map_err(|_| StoreError::Protection)?
            .to_le_bytes(),
    );
    out.extend_from_slice(payload);
    let tag = sha256::digest(&out);
    out.extend_from_slice(&tag);
    Ok(out)
}

fn ledger_unwrap(payload: &[u8], expected_kind: u8) -> Result<Vec<u8>, StoreError> {
    if payload.len() < LEDGER_WRAP_HEADER + LEDGER_WRAP_TAG
        || payload[..8] != LEDGER_WRAP_MAGIC
        || u16::from_le_bytes([payload[8], payload[9]]) != LEDGER_WRAP_VERSION
        || payload[10] != expected_kind
        || payload[11] != 0
    {
        return Err(StoreError::Decode);
    }
    let len =
        u32::from_le_bytes(payload[12..16].try_into().map_err(|_| StoreError::Decode)?) as usize;
    let expected_len = LEDGER_WRAP_HEADER
        .checked_add(len)
        .and_then(|value| value.checked_add(LEDGER_WRAP_TAG))
        .ok_or(StoreError::Decode)?;
    if payload.len() != expected_len || len > BUDGET_MAX_BYTES {
        return Err(StoreError::Decode);
    }
    let tag_start = LEDGER_WRAP_HEADER + len;
    let expected_tag = sha256::digest(&payload[..tag_start]);
    let actual_tag: [u8; DIGEST_LEN] = payload[tag_start..]
        .try_into()
        .map_err(|_| StoreError::Decode)?;
    if expected_tag != actual_tag {
        return Err(StoreError::Decode);
    }
    Ok(payload[LEDGER_WRAP_HEADER..tag_start].to_vec())
}

/// Windows DPAPI + CNG AES-256-GCM 保护器。
#[cfg(windows)]
pub use dpapi::DpapiProtector;

#[cfg(windows)]
mod dpapi {
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        BCRYPT_AES_ALGORITHM, BCRYPT_ALG_HANDLE, BCRYPT_AUTH_TAG_LENGTH,
        BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO, BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
        BCRYPT_CHAIN_MODE_GCM, BCRYPT_CHAINING_MODE, BCRYPT_FLAGS, BCRYPT_KEY_HANDLE,
        BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        BCryptCloseAlgorithmProvider, BCryptDecrypt, BCryptDestroyKey, BCryptEncrypt,
        BCryptGenRandom, BCryptGenerateSymmetricKey, BCryptGetProperty,
        BCryptOpenAlgorithmProvider, BCryptSetProperty, CRYPT_INTEGER_BLOB,
        CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use windows::core::PCWSTR;

    use super::{
        AeadCipher, BoundPlaintext, CreateOutcome, DpapiKeySlot, ENVELOPE_BINDING_LEN,
        ENVELOPE_NONCE_LEN, ENVELOPE_TAG_LEN, EnvelopeContext, EnvelopeExpectation, KEY_FILE,
        KEY_FILE_MAX_BYTES, KEY_LEN, KeyBinding, PayloadProtector, ProtectionScope, STORE_ID_LEN,
        StoreError, bounded_read, envelope_open, envelope_seal, sys, zeroize,
    };

    const KEY_MAGIC: [u8; 8] = *b"LYKEYDP2";
    const KEY_VERSION: u16 = 2;
    /// DPAPI 可选熵:不同产品/用途的密文不能互换解密。
    const KEY_ENTROPY: &[u8] = b"lueying.personal.memory.key.v1";
    /// DPAPI 输出硬上限:密钥封装后应远小于它。
    const WRAPPED_MAX_BYTES: usize = 64 * 1024;
    /// 保护器自检使用的合成负载长度。
    const SELF_TEST_PAYLOAD: &[u8] = b"lueying.cnng.selftest.v2.synthetic.payload";

    /// 32 字节主密钥;析构时清零。
    pub(super) struct MasterKey(pub(super) [u8; KEY_LEN]);

    impl MasterKey {
        /// 复制一份密钥材料(调用方用独立守卫管理生命周期)。
        fn duplicate(&self) -> Self {
            Self(self.0)
        }
    }

    impl Drop for MasterKey {
        fn drop(&mut self) {
            zeroize(&mut self.0);
        }
    }

    /// 每库一个 DPAPI 主密钥 + 每次封装的 AES-256-GCM。
    pub struct DpapiProtector {
        dir: PathBuf,
        key: Mutex<DpapiKeySlot>,
        self_test: OnceLock<Result<(), StoreError>>,
    }

    impl DpapiProtector {
        /// 绑定持久化目录;不创建目录,也不做任何 I/O(首次使用才加载密钥)。
        pub fn new(dir: impl Into<PathBuf>) -> Self {
            Self {
                dir: dir.into(),
                key: Mutex::new(DpapiKeySlot::Unloaded),
                self_test: OnceLock::new(),
            }
        }

        fn slot(&self) -> std::sync::MutexGuard<'_, DpapiKeySlot> {
            self.key.lock().unwrap_or_else(|error| error.into_inner())
        }

        /// 若密钥文件已存在则加载;不存在且没有库证据时保持 `Missing`。
        fn ensure_loaded(&self) -> Result<Option<KeyBinding>, StoreError> {
            let mut slot = self.slot();
            if let DpapiKeySlot::Unloaded = *slot {
                *slot = match self.load_existing()? {
                    Some((key, binding)) => DpapiKeySlot::Ready(key, binding),
                    None => DpapiKeySlot::Missing,
                };
            }
            match &*slot {
                DpapiKeySlot::Ready(_, binding) => Ok(Some(*binding)),
                DpapiKeySlot::Missing => Ok(None),
                DpapiKeySlot::Unloaded => Ok(None),
                DpapiKeySlot::Failed(error) => Err(*error),
            }
        }

        fn load_existing(&self) -> Result<Option<(MasterKey, KeyBinding)>, StoreError> {
            if matches!(std::fs::symlink_metadata(&self.dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(None);
            }
            let bytes = match bounded_read(&self.dir.join(KEY_FILE), KEY_FILE_MAX_BYTES)? {
                Some(bytes) => bytes,
                None => return Ok(None),
            };
            decode_key_file(&bytes).map(Some)
        }

        fn ready(&self) -> Result<(MasterKey, KeyBinding), StoreError> {
            let mut slot = self.slot();
            if let DpapiKeySlot::Unloaded = *slot {
                *slot = match self.load_existing()? {
                    Some((key, binding)) => DpapiKeySlot::Ready(key, binding),
                    None => DpapiKeySlot::Missing,
                };
            }
            match &*slot {
                DpapiKeySlot::Ready(key, binding) => Ok((key.duplicate(), *binding)),
                DpapiKeySlot::Missing => Err(StoreError::Protection),
                DpapiKeySlot::Unloaded => Err(StoreError::Protection),
                DpapiKeySlot::Failed(error) => Err(*error),
            }
        }

        /// 真实加解密自检:使用**完全独立的临时测试密钥**,合成字节
        /// seal → open 必须一致,篡改 tag/AAD 必须被拒。
        ///
        /// 绝不使用生产主密钥,因此不消耗生产密钥代的调用额度,也不
        /// 依赖任何硬编码的自检预留。
        fn run_self_test(&self) -> Result<(), StoreError> {
            let mut temp_key = [0u8; KEY_LEN];
            sys::random_bytes(&mut temp_key)?;
            let cipher = CngAesGcm::new(&temp_key);
            zeroize(&mut temp_key);
            let cipher = cipher?;
            let ctx = EnvelopeContext {
                store_id: [0u8; STORE_ID_LEN],
                key_generation: 0,
                commit_generation: 1,
                nonce_counter: 1,
                scope: ProtectionScope::Manifest,
                slot: None,
            };
            let sealed = envelope_seal(&cipher, &ctx, SELF_TEST_PAYLOAD)?;
            let expectation = EnvelopeExpectation {
                store_id: None,
                key_generation: None,
                scope: ProtectionScope::Manifest,
                slot: None,
            };
            let mut opened = envelope_open(&cipher, &expectation, &sealed)?;
            let matches = opened.payload == SELF_TEST_PAYLOAD;
            opened.zeroize_payload();
            if !matches {
                return Err(StoreError::Protection);
            }
            let mut tampered_tag = sealed.clone();
            let last = tampered_tag.len() - 1;
            tampered_tag[last] ^= 0x80;
            if envelope_open(&cipher, &expectation, &tampered_tag).is_ok() {
                return Err(StoreError::Protection);
            }
            let mut tampered_aad = sealed;
            let binding_start = super::ENVELOPE_HEADER_LEN;
            tampered_aad[binding_start + ENVELOPE_BINDING_LEN + 1] ^= 0x01;
            if envelope_open(&cipher, &expectation, &tampered_aad).is_ok() {
                return Err(StoreError::Protection);
            }
            Ok(())
        }
    }

    impl PayloadProtector for DpapiProtector {
        fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.seal_bound(
                &EnvelopeContext::unbound(ProtectionScope::Snapshot),
                payload,
            )
        }

        fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.open_bound(
                &EnvelopeExpectation::scoped(ProtectionScope::Snapshot),
                payload,
            )
            .map(|bound| bound.payload)
        }

        fn seal_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            self.seal_bound(&EnvelopeContext::unbound(scope), payload)
        }

        fn open_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            self.open_bound(&EnvelopeExpectation::scoped(scope), payload)
                .map(|bound| bound.payload)
        }

        fn preflight(&self) -> Result<(), StoreError> {
            // 先确认生产密钥可读(若存在);全新库没有密钥也不算失败。
            match self.ensure_loaded() {
                Ok(None) | Ok(Some(_)) => {}
                Err(error) => return Err(error),
            }
            // 自检始终使用独立临时测试密钥:即使生产密钥尚未创建,也能
            // 在任何封装之前证明 CNG AES-256-GCM 可用。
            *self.self_test.get_or_init(|| self.run_self_test())
        }

        fn seal_bound(&self, ctx: &EnvelopeContext, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            let (key, binding) = self.ready()?;
            if binding.store_id != ctx.store_id || binding.key_generation != ctx.key_generation {
                return Err(StoreError::Protection);
            }
            let cipher = CngAesGcm::new(&key.0)?;
            envelope_seal(&cipher, ctx, payload)
        }

        fn open_bound(
            &self,
            expected: &EnvelopeExpectation,
            payload: &[u8],
        ) -> Result<BoundPlaintext, StoreError> {
            let (key, binding) = self.ready()?;
            if let Some(store_id) = expected.store_id
                && store_id != binding.store_id
            {
                return Err(StoreError::Protection);
            }
            if let Some(generation) = expected.key_generation
                && generation != binding.key_generation
            {
                return Err(StoreError::Protection);
            }
            let cipher = CngAesGcm::new(&key.0)?;
            envelope_open(&cipher, expected, payload)
        }

        fn initialize_key(
            &self,
            store_id: [u8; STORE_ID_LEN],
            key_generation: u64,
        ) -> Result<KeyBinding, StoreError> {
            // 已有密钥(含上一次半途建库留下的):采纳赢家绑定,绝不覆盖。
            if let Ok(Some(binding)) = self.ensure_loaded() {
                return Ok(binding);
            }
            let proposed = KeyBinding {
                store_id,
                key_generation: key_generation.max(1),
            };
            let mut secret = [0u8; KEY_LEN];
            sys::random_bytes(&mut secret)?;
            let file = encode_key_file(&mut secret, &proposed)?;
            let path = self.dir.join(KEY_FILE);
            let created = match sys::create_new_file(&path, &file) {
                Ok(outcome) => outcome,
                Err(error) => {
                    zeroize(&mut secret);
                    return Err(error);
                }
            };
            match created {
                CreateOutcome::Created => {
                    *self.slot() = DpapiKeySlot::Ready(MasterKey(secret), proposed);
                    zeroize(&mut secret);
                    Ok(proposed)
                }
                CreateOutcome::Exists => {
                    // 竞争失败:重读赢家密钥并校验,绝不覆盖它。
                    zeroize(&mut secret);
                    match self.load_existing() {
                        Ok(Some((key, binding))) => {
                            *self.slot() = DpapiKeySlot::Ready(key, binding);
                            Ok(binding)
                        }
                        _ => {
                            *self.slot() = DpapiKeySlot::Failed(StoreError::Protection);
                            Err(StoreError::Protection)
                        }
                    }
                }
            }
        }

        fn key_binding(&self) -> Result<Option<KeyBinding>, StoreError> {
            self.ensure_loaded()
        }

        fn key_required(&self) -> bool {
            true
        }

        fn seal_ledger(&self, record: &[u8]) -> Result<Vec<u8>, StoreError> {
            // 账本绝不走正文 GCM:先形成账本自己的版本化记录,再用
            // **独立熵**的 DPAPI 覆盖;正文密钥/信封不参与。
            let mut inner = super::ledger_wrap(super::LEDGER_KIND_CHECKSUM, record)?;
            let mut protected = dpapi_protect_with_entropy(&inner, super::LEDGER_ENTROPY)?;
            let result = super::ledger_wrap(super::LEDGER_KIND_DPAPI, &protected);
            zeroize(&mut inner);
            zeroize(&mut protected);
            result
        }

        fn open_ledger(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            let mut protected = super::ledger_unwrap(payload, super::LEDGER_KIND_DPAPI)?;
            let mut inner = dpapi_unprotect_with_entropy(&protected, super::LEDGER_ENTROPY)?;
            let result = super::ledger_unwrap(&inner, super::LEDGER_KIND_CHECKSUM);
            zeroize(&mut protected);
            zeroize(&mut inner);
            result
        }
    }

    /// 一次操作一个 CNG 句柄:保存是后台低频路径,不为此引入跨线程句柄。
    ///
    /// 句柄用 `Drop` 守卫包装,配置失败、生成失败与成功路径都不会泄漏。
    struct CngAesGcm {
        _provider: AlgGuard,
        key: BCRYPT_KEY_HANDLE,
    }

    /// provider 支持的认证标签长度范围。
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct AuthTagLengths {
        dw_min_length: u32,
        dw_max_length: u32,
        dw_increment: u32,
    }

    impl CngAesGcm {
        fn new(secret: &[u8; KEY_LEN]) -> Result<Self, StoreError> {
            let mut alg = BCRYPT_ALG_HANDLE::default();
            unsafe {
                BCryptOpenAlgorithmProvider(
                    &mut alg,
                    BCRYPT_AES_ALGORITHM,
                    PCWSTR::null(),
                    BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
                )
            }
            .ok()
            .map_err(|_| StoreError::Protection)?;
            // 从这里开始,任何失败都必须先关闭 provider。
            let alg_guard = AlgGuard(alg);

            // GCM 是链式模式,必须在开算法后显式设置;属性值带结尾 NUL。
            let chaining = wide_null_terminated(BCRYPT_CHAIN_MODE_GCM);
            unsafe { BCryptSetProperty(alg.into(), BCRYPT_CHAINING_MODE, &chaining, 0) }
                .ok()
                .map_err(|_| StoreError::Protection)?;

            // `BCRYPT_AUTH_TAG_LENGTH` 是**只读范围结构**,不能回写。
            // 实际标签长度由 `BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO.cbTag`
            // 指定;这里只按规范读取范围并严格校验它支持 16 字节标签。
            let mut raw = [0u8; std::mem::size_of::<AuthTagLengths>()];
            let mut returned = 0u32;
            unsafe {
                BCryptGetProperty(
                    alg.into(),
                    BCRYPT_AUTH_TAG_LENGTH,
                    Some(&mut raw),
                    &mut returned,
                    0,
                )
            }
            .ok()
            .map_err(|_| StoreError::Protection)?;
            if returned as usize != std::mem::size_of::<AuthTagLengths>() {
                return Err(StoreError::Protection);
            }
            let lengths: AuthTagLengths = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
            if !tag_length_supported(
                lengths.dw_min_length,
                lengths.dw_max_length,
                lengths.dw_increment,
                ENVELOPE_TAG_LEN as u32,
            ) {
                return Err(StoreError::Protection);
            }

            // provider 句柄继续由 `Self` 持有;生成密钥失败时显式关闭。
            let mut key = BCRYPT_KEY_HANDLE::default();
            unsafe { BCryptGenerateSymmetricKey(alg, &mut key, None, secret, 0) }
                .ok()
                .map_err(|_| StoreError::Protection)?;
            Ok(Self {
                _provider: alg_guard,
                key,
            })
        }

        /// 构造真正的同步调用作用域内的认证参数。
        ///
        /// 所有指针都指向调用方独占缓冲;该结构绝不返回、绝不跨调用保存。
        fn auth_info(
            nonce: &mut [u8; ENVELOPE_NONCE_LEN],
            aad: &mut [u8],
            tag: &mut [u8; ENVELOPE_TAG_LEN],
        ) -> Result<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO, StoreError> {
            Ok(BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
                cbSize: u32::try_from(std::mem::size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>())
                    .map_err(|_| StoreError::Protection)?,
                dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
                pbNonce: nonce.as_mut_ptr(),
                cbNonce: u32::try_from(nonce.len()).map_err(|_| StoreError::Protection)?,
                pbAuthData: aad.as_mut_ptr(),
                cbAuthData: u32::try_from(aad.len()).map_err(|_| StoreError::Protection)?,
                pbTag: tag.as_mut_ptr(),
                cbTag: u32::try_from(tag.len()).map_err(|_| StoreError::Protection)?,
                pbMacContext: std::ptr::null_mut(),
                cbMacContext: 0,
                cbAAD: 0,
                cbData: 0,
                dwFlags: 0,
            })
        }
    }

    impl AeadCipher for CngAesGcm {
        fn random_nonce(&self, nonce: &mut [u8]) -> Result<(), StoreError> {
            if nonce.len() != ENVELOPE_NONCE_LEN {
                return Err(StoreError::Protection);
            }
            unsafe { BCryptGenRandom(None, nonce, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
                .ok()
                .map_err(|_| StoreError::Protection)
        }

        fn seal(
            &self,
            nonce: &[u8],
            aad: &[u8],
            plaintext: &[u8],
        ) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
            if nonce.len() != ENVELOPE_NONCE_LEN {
                return Err(StoreError::Protection);
            }
            let plaintext_len =
                u32::try_from(plaintext.len()).map_err(|_| StoreError::Protection)?;
            if plaintext.len() > u32::MAX as usize / 2 {
                return Err(StoreError::Protection);
            }
            // 独占缓冲:nonce/aad/tag 都复制成本次调用的局部对象,绝不把共享
            // 切片转成可能被 CNG 写入的裸指针。
            let mut nonce_buf = [0u8; ENVELOPE_NONCE_LEN];
            nonce_buf.copy_from_slice(nonce);
            let mut aad_buf = aad.to_vec();
            let mut tag_buf = [0u8; ENVELOPE_TAG_LEN];
            let mut out = vec![0u8; plaintext.len()];
            let mut written = 0u32;
            let status = {
                let mut info = Self::auth_info(&mut nonce_buf, &mut aad_buf, &mut tag_buf)?;
                unsafe {
                    BCryptEncrypt(
                        self.key,
                        (!plaintext.is_empty()).then_some(plaintext),
                        Some((&mut info as *mut BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO).cast()),
                        None,
                        (!out.is_empty()).then_some(out.as_mut_slice()),
                        &mut written,
                        BCRYPT_FLAGS(0),
                    )
                }
            };
            zeroize(&mut aad_buf);
            if status.is_err() || written != plaintext_len || out.len() != plaintext.len() {
                zeroize(&mut out);
                zeroize(&mut tag_buf);
                return Err(StoreError::Protection);
            }
            Ok((out, tag_buf.to_vec()))
        }

        fn open(
            &self,
            nonce: &[u8],
            aad: &[u8],
            ciphertext: &[u8],
            tag: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            if nonce.len() != ENVELOPE_NONCE_LEN || tag.len() != ENVELOPE_TAG_LEN {
                return Err(StoreError::Protection);
            }
            let ciphertext_len =
                u32::try_from(ciphertext.len()).map_err(|_| StoreError::Protection)?;
            if ciphertext.len() > u32::MAX as usize / 2 {
                return Err(StoreError::Protection);
            }
            let mut nonce_buf = [0u8; ENVELOPE_NONCE_LEN];
            nonce_buf.copy_from_slice(nonce);
            let mut aad_buf = aad.to_vec();
            let mut tag_buf = [0u8; ENVELOPE_TAG_LEN];
            tag_buf.copy_from_slice(tag);
            let mut out = vec![0u8; ciphertext.len()];
            let mut written = 0u32;
            let status = {
                let mut info = Self::auth_info(&mut nonce_buf, &mut aad_buf, &mut tag_buf)?;
                unsafe {
                    BCryptDecrypt(
                        self.key,
                        (!ciphertext.is_empty()).then_some(ciphertext),
                        Some((&mut info as *mut BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO).cast()),
                        None,
                        (!out.is_empty()).then_some(out.as_mut_slice()),
                        &mut written,
                        BCRYPT_FLAGS(0),
                    )
                }
            };
            zeroize(&mut aad_buf);
            zeroize(&mut tag_buf);
            if status.is_err() || written != ciphertext_len {
                zeroize(&mut out);
                return Err(StoreError::Protection);
            }
            Ok(out)
        }
    }

    /// 回归测试入口:私有句柄无法从 `mod tests` 直接构造,这里用最小包装
    /// 覆盖「provider 活到实例析构」的真实路径(SPEC §8.1 Bug 2)。
    #[cfg(test)]
    pub(in crate::memory_store) fn cng_round_trip(
        secret: &[u8; KEY_LEN],
    ) -> Result<(), StoreError> {
        let cipher = CngAesGcm::new(secret)?;
        let mut nonce = [0u8; ENVELOPE_NONCE_LEN];
        cipher.random_nonce(&mut nonce)?;
        let aad = b"stage0-0b-cng-lifecycle";
        let plaintext = b"provider must outlive the symmetric key";
        let (ciphertext, tag) = cipher.seal(&nonce, aad, plaintext)?;
        if cipher.open(&nonce, aad, &ciphertext, &tag)?.as_slice() != plaintext.as_slice() {
            return Err(StoreError::Protection);
        }
        // 同一实例上标签必须仍被认证:句柄在解密路径同样有效。
        let mut tampered = tag.clone();
        tampered[0] ^= 0x80;
        if cipher.open(&nonce, aad, &ciphertext, &tampered).is_ok() {
            return Err(StoreError::Protection);
        }
        Ok(())
    }

    impl Drop for CngAesGcm {
        fn drop(&mut self) {
            unsafe {
                let _ = BCryptDestroyKey(self.key);
            }
        }
    }

    /// provider 句柄的 RAII 守卫。
    struct AlgGuard(BCRYPT_ALG_HANDLE);

    impl Drop for AlgGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = BCryptCloseAlgorithmProvider(self.0, 0);
            }
        }
    }

    /// 标签长度是否被 provider 支持。
    ///
    /// `dwIncrement == 0` 是固定长度 provider:必须 `min == max` 且等于目标。
    fn tag_length_supported(min: u32, max: u32, increment: u32, wanted: u32) -> bool {
        if wanted < min || wanted > max {
            return false;
        }
        if increment == 0 {
            return min == max && wanted == min;
        }
        (wanted - min) % increment == 0
    }

    /// `PCWSTR` 常量转成 BCrypt 需要的「UTF-16 + 结尾 NUL」字节串。
    fn wide_null_terminated(text: PCWSTR) -> Vec<u8> {
        let units = unsafe { text.as_wide() };
        let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes
    }

    /// DPAPI 输出 blob 的 RAII 守卫:先清零再 `LocalFree`,零长度也不碰 null。
    struct BlobGuard(CRYPT_INTEGER_BLOB);

    impl BlobGuard {
        fn bytes(&self) -> Result<&[u8], StoreError> {
            if self.0.cbData == 0 {
                return Ok(&[]);
            }
            if self.0.pbData.is_null() {
                return Err(StoreError::Protection);
            }
            let len = self.0.cbData as usize;
            if len > WRAPPED_MAX_BYTES {
                return Err(StoreError::Protection);
            }
            Ok(unsafe { std::slice::from_raw_parts(self.0.pbData, len) })
        }

        fn to_vec_bounded(&self) -> Result<Vec<u8>, StoreError> {
            Ok(self.bytes()?.to_vec())
        }
    }

    impl Drop for BlobGuard {
        fn drop(&mut self) {
            if self.0.pbData.is_null() {
                return;
            }
            unsafe {
                std::ptr::write_bytes(self.0.pbData, 0, self.0.cbData as usize);
                let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
            }
            self.0.pbData = std::ptr::null_mut();
            self.0.cbData = 0;
        }
    }

    fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, StoreError> {
        dpapi_protect_with_entropy(plain, KEY_ENTROPY)
    }

    fn dpapi_protect_with_entropy(
        plain: &[u8],
        entropy_seed: &[u8],
    ) -> Result<Vec<u8>, StoreError> {
        if plain.len() > WRAPPED_MAX_BYTES {
            return Err(StoreError::Protection);
        }
        let mut input = plain.to_vec();
        let mut entropy = entropy_seed.to_vec();
        let input_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(input.len()).map_err(|_| StoreError::Protection)?,
            pbData: input.as_mut_ptr(),
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(entropy.len()).map_err(|_| StoreError::Protection)?,
            pbData: entropy.as_mut_ptr(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let protected = unsafe {
            CryptProtectData(
                &input_blob,
                PCWSTR::null(),
                Some(&entropy_blob),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        zeroize(&mut input);
        zeroize(&mut entropy);
        protected.map_err(|_| StoreError::Protection)?;
        let guard = BlobGuard(output);
        guard.to_vec_bounded()
    }

    fn dpapi_unprotect(blob: &[u8]) -> Result<Vec<u8>, StoreError> {
        dpapi_unprotect_with_entropy(blob, KEY_ENTROPY)
    }

    fn dpapi_unprotect_with_entropy(
        blob: &[u8],
        entropy_seed: &[u8],
    ) -> Result<Vec<u8>, StoreError> {
        if blob.is_empty() || blob.len() > WRAPPED_MAX_BYTES {
            return Err(StoreError::Protection);
        }
        let mut input = blob.to_vec();
        let mut entropy = entropy_seed.to_vec();
        let input_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(input.len()).map_err(|_| StoreError::Protection)?,
            pbData: input.as_mut_ptr(),
        };
        let entropy_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(entropy.len()).map_err(|_| StoreError::Protection)?,
            pbData: entropy.as_mut_ptr(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        let unprotected = unsafe {
            CryptUnprotectData(
                &input_blob,
                None,
                Some(&entropy_blob),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        zeroize(&mut input);
        zeroize(&mut entropy);
        unprotected.map_err(|_| StoreError::Protection)?;
        let guard = BlobGuard(output);
        guard.to_vec_bounded()
    }

    fn encode_key_file(
        secret: &mut [u8; KEY_LEN],
        binding: &KeyBinding,
    ) -> Result<Vec<u8>, StoreError> {
        let mut wrapped = dpapi_protect(secret)?;
        let mut file = Vec::with_capacity(12 + STORE_ID_LEN + 8 + wrapped.len());
        file.extend_from_slice(&KEY_MAGIC);
        file.extend_from_slice(&KEY_VERSION.to_le_bytes());
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&binding.store_id);
        file.extend_from_slice(&binding.key_generation.to_le_bytes());
        file.extend_from_slice(&wrapped);
        zeroize(&mut wrapped);
        Ok(file)
    }

    fn decode_key_file(bytes: &[u8]) -> Result<(MasterKey, KeyBinding), StoreError> {
        let header_len = 12 + STORE_ID_LEN + 8;
        if bytes.len() <= header_len || bytes[..8] != KEY_MAGIC {
            return Err(StoreError::Protection);
        }
        if u16::from_le_bytes([bytes[8], bytes[9]]) != KEY_VERSION {
            return Err(StoreError::Protection);
        }
        if u16::from_le_bytes([bytes[10], bytes[11]]) != 0 {
            return Err(StoreError::Protection);
        }
        let mut store_id = [0u8; STORE_ID_LEN];
        store_id.copy_from_slice(&bytes[12..12 + STORE_ID_LEN]);
        let key_generation = u64::from_le_bytes(
            bytes[12 + STORE_ID_LEN..header_len]
                .try_into()
                .map_err(|_| StoreError::Protection)?,
        );
        if key_generation == 0 {
            return Err(StoreError::Protection);
        }
        let mut secret = dpapi_unprotect(&bytes[header_len..])?;
        if secret.len() != KEY_LEN {
            zeroize(&mut secret);
            return Err(StoreError::Protection);
        }
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(&secret);
        zeroize(&mut secret);
        Ok((
            MasterKey(key),
            KeyBinding {
                store_id,
                key_generation,
            },
        ))
    }
}

/// 加载降级原因。出现这些原因时调用方必须按 fail-safe 处理。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DegradedReason {
    /// 两个快照槽都无法解码;内存状态安全降级为空。
    BothSnapshotsCorrupt,
    /// 墓碑文件损坏;无法保证撤回复原,必须关闭个人记忆查询。
    TombstonesCorrupt,
    /// 受保护密钥/认证加密不可用;必须禁用持久化,绝不回落到明文。
    ProtectionUnavailable,
    /// 快照存在但读取本身失败(权限/介质/路径异常)。
    ///
    /// 这**不是**空库:无法证明旧数据不存在时必须禁写,绝不能用空状态覆盖。
    StorageUnreadable,
    /// 库存在证据,但认证删除基线(墓碑)缺失、被回滚或与清单不符。
    ///
    /// 无法证明最新删除高水位下界,必须隔离:绝不默认空墓碑,绝不回退到
    /// 可能含已删词的旧槽。
    DeletionBaselineMissing,
    /// 认证提交清单缺失/损坏/不可认证,无法证明槽位与删除基线的新鲜性。
    CommitManifestInvalid,
    /// 调用额度账本缺失/损坏/被回滚,无法证明该密钥代剩余调用额度。
    ///
    /// 额度不明时绝不猜测、绝不重置:必须换钥或显式迁移。
    InvocationBudgetInvalid,
    /// 调用额度已耗尽,必须换钥后才能继续写入。
    InvocationBudgetExhausted,
    /// 隔离标记存在但不可认证/不可读取:只有明确 `NotFound` 才能当作无标记。
    IsolationMarkerInvalid,
}

/// 可恢复但不致命的加载说明。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryReason {
    /// 元数据缺失,按修订号选择完好槽位。
    MetadataMissing,
    /// 元数据损坏,按修订号选择完好槽位。
    MetadataCorrupt,
    /// 主槽损坏或长度/修订号不符,已回退到另一完好槽位。
    ActiveSlotCorrupt,
}

/// 一次加载的结果。
#[derive(Clone, Debug)]
pub struct LoadReport {
    /// 已合并独立墓碑的原始状态;调用方必须再走 `Consolidator::restore`
    /// 才会先应用墓碑、再重建索引。
    pub state: ConsolidatorState,
    pub slot: Option<Slot>,
    pub revision: MemoryRevision,
    pub recovery: Option<RecoveryReason>,
    pub degraded: Option<DegradedReason>,
    pub tombstones_loaded: bool,
    /// 磁盘上该密钥代已耐久预留的调用额度序号。
    pub budget_reserved: u64,
    /// 该密钥代的调用额度上限。
    pub budget_limit: u64,
    /// 库的密钥代(与 `store_generation` 同值,兼容两种命名)。
    pub key_generation: u64,
    /// 库代;当前实现与密钥代一致,便于验收按「库代」读取。
    pub store_generation: u64,
    /// 已认证清单声明的提交代。
    pub commit_generation: u64,
    /// 本次加载状态已经纳入的删除代。
    pub included_deletion_epoch: u64,
    /// `included_deletion_epoch` 的兼容别名。
    pub deletion_epoch: u64,
    /// 更短的历史命名别名。
    pub included_epoch: u64,
    /// 本次加载能诚实证明的耐久等级;加载不可能抬高原始写入等级。
    pub durability: DurabilityAckLevel,
    /// `durability` 的兼容别名(可证等级)。
    pub provable_level: DurabilityAckLevel,
    /// 磁盘上是否存在有效的隔离标记(只报告,不代替调用方的 fail-closed)。
    pub isolation_marker: bool,
    /// 本地抗回滚边界;整目录一致回滚需要外部可信锚。
    pub rollback_boundary: LocalRollbackBoundary,
}

/// 一次保存的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SaveReport {
    pub slot: Slot,
    pub revision: MemoryRevision,
    pub bytes: usize,
    /// 本次提交实际拿到的耐久 ACK 等级。只有 `PowerLossVerified` 才能
    /// 被调用方当作掉电耐久;仅进程崩溃安全时为 `ProcessCrashSafe`。
    pub durability: DurabilityAckLevel,
    /// 本次提交完成后已预留的调用额度序号(含失败/中断计耗)。
    pub budget_reserved: u64,
    /// 该密钥代的调用额度上限。
    pub budget_limit: u64,
    /// 库的密钥代(与 `store_generation` 同值)。
    pub key_generation: u64,
    /// 库代;当前实现与密钥代一致。
    pub store_generation: u64,
    /// 本次提交写入的提交代。
    pub commit_generation: u64,
    /// 本次快照已经纳入的删除代(= `save_at` 的入参)。
    pub included_deletion_epoch: u64,
    /// `included_deletion_epoch` 的兼容别名。
    pub deletion_epoch: u64,
    /// 更短的历史命名别名。
    pub included_epoch: u64,
    /// `durability` 的兼容别名(可证等级)。
    pub provable_level: DurabilityAckLevel,
    /// 本地抗回滚边界;整目录一致回滚需要外部可信锚。
    pub rollback_boundary: LocalRollbackBoundary,
}

/// 一次提交的进程内身份与额度状态。
#[derive(Clone, Copy, Debug)]
struct PersistState {
    /// 是否已经知道磁盘上的库身份(加载成功或刚完成首建)。
    loaded: bool,
    store_id: [u8; STORE_ID_LEN],
    key_generation: u64,
    commit_generation: u64,
    /// 已采纳的删除基线代次(可能比清单新:崩溃在清单切换前)。
    tombstone_generation: u64,
    /// 已确认纳入持久快照的删除代;只能单调不减。
    deletion_epoch: u64,
    /// 已耐久预留的调用额度序号(历史名 `nonce_counter`)。
    budget_reserved: u64,
    budget_limit: u64,
    /// 测试/诊断用额度覆盖;None 表示沿用持久化账本。
    budget_limit_override: Option<u64>,
}

impl PersistState {
    fn fresh() -> Self {
        Self {
            loaded: false,
            store_id: [0u8; STORE_ID_LEN],
            key_generation: 0,
            commit_generation: 0,
            tombstone_generation: 0,
            deletion_epoch: 0,
            budget_reserved: 0,
            budget_limit: INVOCATION_BUDGET_LIMIT,
            budget_limit_override: None,
        }
    }
}

/// 测试故障点。生产构建不包含这个枚举。
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TestFault {
    #[default]
    None,
    /// 额度账本已耐久落盘,但在任何正文封装之前模拟断电。
    StopAfterBudgetReservation,
    /// 墓碑已落盘,模拟清单切换前断电。
    StopAfterTombstoneWrite,
    /// 墓碑 + 快照已落盘,模拟清单切换前断电。
    StopAfterSnapshotWrite,
    /// 清单已落盘,模拟拿到耐久 ACK 之前断电。
    StopAfterManifestWrite,
    /// 目录刷写失败:绝不签发耐久 ACK。
    DirectoryFlushFailure,
    /// 锁内模拟另一写者绕过锁推进清单代次。
    DriftAfterBudgetReservation,
    /// 首次独立账本发布之前停止(尚未写任何账本)。
    StopBeforeFirstLedgerPublication,
    /// 首次独立零账发布之后、生产密钥/任何正文之前停止。
    StopAfterFirstLedgerPublication,
    /// 预留账本写成功但目录耐久未被证明:必须拒绝正文封装。
    UnprovenReservationDurability,
    /// 第一次正文封装之前/之后停止。
    StopBeforeTombstoneSeal,
    StopAfterTombstoneSeal,
    /// 第二次正文封装之前/之后停止。
    StopBeforeSnapshotSeal,
    StopAfterSnapshotSeal,
    /// 第三次正文封装之前/之后停止。
    StopBeforeManifestSeal,
    StopAfterManifestSeal,
    /// 末账(提交标记)写入失败:不返回成功 ACK。
    FinalLedgerFailure,
}

#[cfg(test)]
impl TestFault {
    const fn fails_directory_sync(self) -> bool {
        matches!(self, Self::DirectoryFlushFailure)
    }
}

/// 按密钥代持久化的调用额度账本。
///
/// 账本是**版本化独立认证记录**,放在 `invocation.budget`。Windows 生产
/// 路径用现有 DPAPI(独立熵)封装,绝不借用墓碑/快照/清单的正文 GCM 信封;
/// 测试/非 Windows 使用独立版本化记录 + 完整性标签。它只含计数器、代次
/// 与库绑定,不含个人正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InvocationBudget {
    store_id: [u8; STORE_ID_LEN],
    key_generation: u64,
    limit: u64,
    reserved: u64,
    /// 已确认提交的最高代次。预留在提交前写,提交后再写一次水位;
    /// 两者之间崩溃时清单可以比水位新一代,但绝不允许更旧。
    committed_generation: u64,
    /// 已确认纳入快照的删除代。预留阶段保留上一已确认值,末账阶段
    /// 推进到本次 `included_epoch`;绝不允许回退。
    deletion_epoch: u64,
}

impl InvocationBudget {
    const ENCODED_LEN: usize = 8 + 2 + 2 + STORE_ID_LEN + 5 * 8 + 8;

    fn encode(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::ENCODED_LEN);
        bytes.extend_from_slice(&BUDGET_MAGIC);
        bytes.extend_from_slice(&BUDGET_VERSION.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&self.store_id);
        bytes.extend_from_slice(&self.key_generation.to_le_bytes());
        bytes.extend_from_slice(&self.limit.to_le_bytes());
        bytes.extend_from_slice(&self.reserved.to_le_bytes());
        bytes.extend_from_slice(&self.committed_generation.to_le_bytes());
        bytes.extend_from_slice(&self.deletion_epoch.to_le_bytes());
        let checksum = snapshot::checksum64(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        debug_assert_eq!(bytes.len(), Self::ENCODED_LEN);
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        const HEADER: usize = 8 + 2 + 2 + STORE_ID_LEN + 5 * 8;
        if bytes.len() != HEADER + 8 || bytes[..8] != BUDGET_MAGIC {
            return Err(StoreError::Decode);
        }
        if u16::from_le_bytes([bytes[8], bytes[9]]) != BUDGET_VERSION {
            return Err(StoreError::Decode);
        }
        if u16::from_le_bytes([bytes[10], bytes[11]]) != 0 {
            return Err(StoreError::Decode);
        }
        let stored =
            u64::from_le_bytes(bytes[HEADER..].try_into().map_err(|_| StoreError::Decode)?);
        if snapshot::checksum64(&bytes[..HEADER]) != stored {
            return Err(StoreError::Decode);
        }
        let mut store_id = [0u8; STORE_ID_LEN];
        store_id.copy_from_slice(&bytes[12..12 + STORE_ID_LEN]);
        let key_generation = u64::from_le_bytes(
            bytes[12 + STORE_ID_LEN..20 + STORE_ID_LEN]
                .try_into()
                .map_err(|_| StoreError::Decode)?,
        );
        let limit = u64::from_le_bytes(
            bytes[20 + STORE_ID_LEN..28 + STORE_ID_LEN]
                .try_into()
                .map_err(|_| StoreError::Decode)?,
        );
        let reserved = u64::from_le_bytes(
            bytes[28 + STORE_ID_LEN..36 + STORE_ID_LEN]
                .try_into()
                .map_err(|_| StoreError::Decode)?,
        );
        let committed_generation = u64::from_le_bytes(
            bytes[36 + STORE_ID_LEN..44 + STORE_ID_LEN]
                .try_into()
                .map_err(|_| StoreError::Decode)?,
        );
        let deletion_epoch = u64::from_le_bytes(
            bytes[44 + STORE_ID_LEN..52 + STORE_ID_LEN]
                .try_into()
                .map_err(|_| StoreError::Decode)?,
        );
        if store_id.iter().all(|&byte| byte == 0)
            || key_generation == 0
            || limit == 0
            || limit > INVOCATION_BUDGET_LIMIT
        {
            return Err(StoreError::Decode);
        }
        if reserved > limit || committed_generation > reserved {
            return Err(StoreError::Decode);
        }
        Ok(Self {
            store_id,
            key_generation,
            limit,
            reserved,
            committed_generation,
            deletion_epoch,
        })
    }
}

/// 隔离标记的解析结果。
///
/// 新标记绑定库身份与删除代;旧版服务写入固定文本时以 `legacy=true`
/// 识别,绝不把坏字节或读错当成「无标记」。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IsolationMarker {
    pub store_id: [u8; STORE_ID_LEN],
    pub key_generation: u64,
    pub deletion_epoch: u64,
    /// 是否为旧服务写入的无身份固定文本。
    pub legacy: bool,
}

impl IsolationMarker {
    /// 当前标记是否绑定了具体库身份。
    pub const fn is_identity_bound(self) -> bool {
        !self.legacy && self.key_generation != 0
    }
}

fn encode_isolation_marker(marker: IsolationMarker) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + STORE_ID_LEN + 2 * 8 + 8);
    bytes.extend_from_slice(&ISOLATION_MARKER_MAGIC);
    bytes.extend_from_slice(&ISOLATION_MARKER_VERSION.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&marker.store_id);
    bytes.extend_from_slice(&marker.key_generation.to_le_bytes());
    bytes.extend_from_slice(&marker.deletion_epoch.to_le_bytes());
    let checksum = snapshot::checksum64(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

fn decode_isolation_marker(bytes: &[u8]) -> Result<IsolationMarker, StoreError> {
    if bytes == LEGACY_ISOLATION_MARKER_BODY {
        return Ok(IsolationMarker {
            store_id: [0u8; STORE_ID_LEN],
            key_generation: 0,
            deletion_epoch: 0,
            legacy: true,
        });
    }
    const HEADER: usize = 12 + STORE_ID_LEN + 2 * 8;
    if bytes.len() != HEADER + 8 || bytes[..8] != ISOLATION_MARKER_MAGIC {
        return Err(StoreError::Decode);
    }
    if u16::from_le_bytes([bytes[8], bytes[9]]) != ISOLATION_MARKER_VERSION {
        return Err(StoreError::Decode);
    }
    if u16::from_le_bytes([bytes[10], bytes[11]]) != 0 {
        return Err(StoreError::Decode);
    }
    let stored = u64::from_le_bytes(bytes[HEADER..].try_into().map_err(|_| StoreError::Decode)?);
    if snapshot::checksum64(&bytes[..HEADER]) != stored {
        return Err(StoreError::Decode);
    }
    let mut store_id = [0u8; STORE_ID_LEN];
    store_id.copy_from_slice(&bytes[12..12 + STORE_ID_LEN]);
    let key_generation = u64::from_le_bytes(
        bytes[12 + STORE_ID_LEN..20 + STORE_ID_LEN]
            .try_into()
            .map_err(|_| StoreError::Decode)?,
    );
    let deletion_epoch = u64::from_le_bytes(
        bytes[20 + STORE_ID_LEN..28 + STORE_ID_LEN]
            .try_into()
            .map_err(|_| StoreError::Decode)?,
    );
    if store_id.iter().all(|&byte| byte == 0) || key_generation == 0 {
        return Err(StoreError::Decode);
    }
    Ok(IsolationMarker {
        store_id,
        key_generation,
        deletion_epoch,
        legacy: false,
    })
}

/// 双槽原子持久化存储。
pub struct MemoryStore {
    dir: PathBuf,
    /// 当前主槽。加载恢复后同步到内存,保证下一次写盘不覆盖唯一完好槽。
    active: AtomicU8,
    revision: AtomicU64,
    protector: Box<dyn PayloadProtector>,
    writes: u64,
    /// 一旦命中不可恢复的损坏/保护失败,本进程内拒绝一切写盘。
    blocked: AtomicU8,
    /// 便于诊断「本进程是否已 fail-closed」。
    protection_failed: AtomicBool,
    /// 库身份、代次与调用额度(跨加载/提交保持一致)。
    state: Mutex<PersistState>,
    /// 故障注入只影响测试进程,不进入生产行为。
    #[cfg(test)]
    faults: Mutex<TestFault>,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStore")
            .field("dir", &self.dir)
            .field("active", &self.active_slot())
            .field("revision", &self.revision())
            .field("writes", &self.writes)
            .field("blocked", &self.blocked.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl MemoryStore {
    /// 新建存储句柄;不创建目录,也不做任何 I/O。
    ///
    /// Windows 上强制使用 [`DpapiProtector`],任何生产调用方都不可能
    /// 意外落回明文;非 Windows 使用仅测试/占位的 `IdentityProtector`。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        #[cfg(windows)]
        let protector: Box<dyn PayloadProtector> = Box::new(DpapiProtector::new(dir.clone()));
        #[cfg(not(windows))]
        let protector: Box<dyn PayloadProtector> = Box::new(IdentityProtector);
        Self {
            dir,
            active: AtomicU8::new(Slot::A.code()),
            revision: AtomicU64::new(0),
            protector,
            writes: 0,
            blocked: AtomicU8::new(BLOCK_NONE),
            protection_failed: AtomicBool::new(false),
            state: Mutex::new(PersistState::fresh()),
            #[cfg(test)]
            faults: Mutex::new(TestFault::None),
        }
    }

    /// 显式无保护存储:只允许非 Windows 与测试使用。
    ///
    /// Windows 生产构建里这个函数不存在,避免任何调用方绕过 DPAPI。
    #[cfg(any(test, not(windows)))]
    pub fn new_unprotected_for_test(dir: impl Into<PathBuf>) -> Self {
        Self::with_protector(dir, Box::new(IdentityProtector))
    }

    /// 新建存储句柄并指定负载保护实现。
    ///
    /// 只给非 Windows 与单元测试使用;Windows 生产构建里不存在这个入口,
    /// 防止任何调用方注入明文保护器。
    #[cfg(any(test, not(windows)))]
    pub fn with_protector(dir: impl Into<PathBuf>, protector: Box<dyn PayloadProtector>) -> Self {
        let mut store = Self::new(dir);
        store.protector = protector;
        store
    }

    /// 仅供测试/诊断:把调用额度覆盖到可测范围。
    ///
    /// 历史方法名保留以兼容现有调用;它设置的是**调用额度**而不是 nonce。
    #[cfg(any(test, not(windows)))]
    pub fn set_nonce_budget_for_test(&mut self, budget: u64) {
        let mut state = self.persist_state();
        state.budget_limit_override = Some(budget);
    }

    /// 仅供测试/诊断:设置调用额度(语义明确的新名字)。
    #[cfg(any(test, not(windows)))]
    pub fn set_invocation_budget_for_test(&mut self, budget: u64) {
        self.set_nonce_budget_for_test(budget);
    }

    /// 仅供测试:注入单次故障点。
    #[cfg(test)]
    pub(crate) fn set_test_fault(&mut self, fault: TestFault) {
        *self
            .faults
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = fault;
    }

    /// 存储目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 当前主槽(加载恢复后会同步)。
    pub fn active_slot(&self) -> Slot {
        Slot::from_code(self.active.load(Ordering::Acquire)).unwrap_or(Slot::A)
    }

    /// 上次成功写入/加载的修订号。
    pub fn revision(&self) -> MemoryRevision {
        MemoryRevision(self.revision.load(Ordering::Acquire))
    }

    /// 成功写入次数。
    pub const fn writes(&self) -> u64 {
        self.writes
    }

    /// 本进程是否已因保护失败/证据损坏而锁存为禁写。
    pub fn is_blocked(&self) -> bool {
        self.blocked.load(Ordering::Acquire) != BLOCK_NONE
    }

    /// 保护层是否已明确不可用(密钥缺失/损坏/认证失败)。
    pub fn protection_failed(&self) -> bool {
        self.protection_failed.load(Ordering::Acquire)
    }

    /// 已耐久预留的调用额度序号(诊断/验收用)。
    ///
    /// 方法名为历史兼容保留。它**不是** nonce 计数器,也不影响 nonce 的
    /// 生成:每次封装仍然独立取 96-bit 随机 nonce。
    pub fn nonce_counter(&self) -> u64 {
        self.persist_state().budget_reserved
    }

    /// 已耐久预留的调用额度序号。
    pub fn budget_reserved(&self) -> u64 {
        self.persist_state().budget_reserved
    }

    /// 当前密钥代的调用额度上限。
    pub fn budget_limit(&self) -> u64 {
        self.persist_state().budget_limit
    }

    /// 已持久化的提交代次(诊断/验收用)。
    pub fn commit_generation(&self) -> u64 {
        self.persist_state().commit_generation
    }

    /// 读取隔离标记。
    ///
    /// **只有明确 `NotFound`** 返回 `Ok(false)`;目录占位、坏字节、超长、
    /// 身份不符或读取失败一律返回错误,绝不把「看不清」当成「无标记」。
    /// 读操作用与写入相同的跨会话排他锁。
    pub fn read_isolation_marker(&self) -> Result<bool, StoreError> {
        Ok(self.read_isolation_marker_record()?.is_some())
    }

    /// 读取并解析隔离标记记录。
    pub fn read_isolation_marker_record(&self) -> Result<Option<IsolationMarker>, StoreError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(StoreError::Io),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(StoreError::Io),
        }
        let _guard = acquire_write_lock(&self.dir)?;
        self.read_isolation_marker_locked()
    }

    /// [`Self::read_isolation_marker`] 的语义化别名。
    pub fn has_isolation_marker(&self) -> Result<bool, StoreError> {
        self.read_isolation_marker()
    }

    /// [`Self::read_isolation_marker`] 的兼容别名。
    pub fn isolation_marker_present(&self) -> Result<bool, StoreError> {
        self.read_isolation_marker()
    }

    /// 写入隔离标记。
    ///
    /// 与库文件使用同一把跨会话排他锁、同一库身份(加载后绑定
    /// `store_id`/`key_generation`)与同等级原子替换 + 目录刷写。未加载时
    /// 只能写旧服务兼容的固定文本标记;加载后写入带身份与删除代的记录。
    pub fn write_isolation_marker(&mut self) -> Result<(), StoreError> {
        let epoch = self.persist_state().deletion_epoch;
        self.write_isolation_marker_at(epoch)
    }

    /// 写入绑定指定删除代的隔离标记。
    pub fn write_isolation_marker_at(&mut self, deletion_epoch: u64) -> Result<(), StoreError> {
        sys::ensure_dir(&self.dir)?;
        let _guard = acquire_write_lock(&self.dir)?;
        let (loaded, store_id, key_generation, durable_epoch) = {
            let state = self.persist_state();
            (
                state.loaded,
                state.store_id,
                state.key_generation,
                state.deletion_epoch,
            )
        };
        let marker = if loaded {
            IsolationMarker {
                store_id,
                key_generation,
                // 标记也不得把已确认删除水位写回旧值。
                deletion_epoch: deletion_epoch.max(durable_epoch),
                legacy: false,
            }
        } else {
            IsolationMarker {
                store_id: [0u8; STORE_ID_LEN],
                key_generation: 0,
                deletion_epoch: 0,
                legacy: true,
            }
        };
        let bytes = if marker.legacy {
            LEGACY_ISOLATION_MARKER_BODY.to_vec()
        } else {
            encode_isolation_marker(marker)
        };
        let ack = write_atomically(&self.dir.join(ISOLATION_MARKER_FILE), &bytes, false)?;
        if !ack.is_power_loss_verified() {
            return Err(StoreError::Io);
        }
        let observed = self.read_isolation_marker_locked()?;
        if observed != Some(marker) {
            return Err(StoreError::Io);
        }
        Ok(())
    }

    /// 清除隔离标记;返回是否真的删除了文件。
    ///
    /// 只在明确 `NotFound` 时返回 `Ok(false)`;删除后必须完成目录刷写并
    /// 回读确认不存在,否则返回错误。
    pub fn clear_isolation_marker(&mut self) -> Result<bool, StoreError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(StoreError::Io),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(StoreError::Io),
        }
        let _guard = acquire_write_lock(&self.dir)?;
        // 先按同一身份规则解析;坏标记/跨库标记不得被悄悄删除。
        if self.read_isolation_marker_locked()?.is_none() {
            return Ok(false);
        }
        remove_file_durably(&self.dir.join(ISOLATION_MARKER_FILE))
    }

    /// [`Self::read_isolation_marker_record`] 的短别名。
    pub fn read_marker(&self) -> Result<Option<IsolationMarker>, StoreError> {
        self.read_isolation_marker_record()
    }

    /// [`Self::write_isolation_marker`] 的短别名。
    pub fn write_marker(&mut self) -> Result<(), StoreError> {
        self.write_isolation_marker()
    }

    /// [`Self::clear_isolation_marker`] 的短别名。
    pub fn clear_marker(&mut self) -> Result<bool, StoreError> {
        self.clear_isolation_marker()
    }

    /// [`Self::write_isolation_marker`] 的兼容别名。
    pub fn write_quarantine_marker(&mut self) -> Result<(), StoreError> {
        self.write_isolation_marker()
    }

    /// [`Self::read_isolation_marker`] 的兼容别名。
    pub fn read_quarantine_marker(&self) -> Result<bool, StoreError> {
        self.read_isolation_marker()
    }

    /// [`Self::clear_isolation_marker`] 的兼容别名。
    pub fn clear_quarantine_marker(&mut self) -> Result<bool, StoreError> {
        self.clear_isolation_marker()
    }

    /// 加载并校验双槽。
    ///
    /// 顺序:预检密钥 → 取排他锁 → 读认证提交清单 → 读认证墓碑 → 逐槽核对
    /// 长度与摘要 → 主槽失败回退备槽 → 合并墓碑。真正「墓碑优先」的派生
    /// 重建由调用方在 `Consolidator::restore` 中完成。
    pub fn load(&self) -> LoadReport {
        self.load_inner().unwrap_or_else(|reason| {
            self.latch(reason.latch);
            empty_report(Some(reason.degraded))
        })
    }

    fn load_inner(&self) -> Result<LoadReport, LoadFailure> {
        // 密钥/保护后端不可用:在读任何文件之前 fail-closed。绝不静默回落到
        // 明文,也绝不把「解不开」当成「空库」继续写。自检失败同样锁存。
        if self.protector.preflight().is_err() {
            self.protection_failed.store(true, Ordering::Release);
            return Err(LoadFailure::protection());
        }

        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(LoadFailure::unreadable()),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(empty_report(None));
            }
            Err(_) => return Err(LoadFailure::unreadable()),
        }

        let _guard = match acquire_write_lock(&self.dir) {
            Ok(guard) => guard,
            // 另一个会话正在提交:本次不暴露、不写盘,但也不锁存——下次还能
            // 正常加载。写路径仍然一律拒绝。
            Err(StoreError::Locked) => {
                return Ok(empty_report(Some(DegradedReason::StorageUnreadable)));
            }
            Err(_) => return Err(LoadFailure::unreadable()),
        };

        // 隔离标记与库文件使用同一把锁。只接受明确 NotFound;坏标记必须
        // 隔离,绝不能被当成「没有标记」继续暴露/写入。
        let isolation_marker_record = match self.read_isolation_marker_locked() {
            Ok(marker) => marker,
            Err(_) => {
                return Err(LoadFailure {
                    degraded: DegradedReason::IsolationMarkerInvalid,
                    latch: BLOCK_EVIDENCE,
                });
            }
        };
        let isolation_marker = isolation_marker_record.is_some();

        let mut state = self.persist_state();
        if !evidence_present(&self.dir).map_err(|_| LoadFailure::unreadable())? {
            // 首建中断可能只留下密钥与额度账本。账本不是个人记忆,但仍
            // 必须在报告里如实带出已预留额度,并拒绝「有已确认提交水位却
            // 没有清单」的证据缺失。
            let key_binding = match self.protector.key_binding() {
                Ok(binding) => binding,
                Err(_) => return Err(LoadFailure::protection()),
            };
            let budget = match self.read_budget(
                key_binding.map(|binding| binding.store_id),
                key_binding.map(|binding| binding.key_generation),
            ) {
                Ok(Some(budget)) => Some(budget),
                Ok(None) => None,
                Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
                Err(_) => return Err(LoadFailure::budget_invalid()),
            };
            // 既有密钥却没有账本:额度不明,只读待换钥,绝不新建零账冒充。
            if key_binding.is_some() && budget.is_none() {
                return Err(LoadFailure::budget_invalid());
            }
            if let (Some(binding), Some(budget)) = (key_binding, budget) {
                if budget.store_id != binding.store_id
                    || budget.key_generation != binding.key_generation
                {
                    return Err(LoadFailure::budget_invalid());
                }
            }
            // 无密钥却有已预留额度:生产密钥丢失,绝不当新库重建。
            if self.protector.key_required()
                && key_binding.is_none()
                && budget.is_some_and(|budget| budget.reserved > 0)
            {
                return Err(LoadFailure::protection());
            }
            if budget.is_some_and(|budget| budget.committed_generation > 0) {
                return Err(LoadFailure::manifest());
            }
            if let Some(budget) = budget {
                if budget.reserved > budget.limit {
                    return Err(LoadFailure::budget_invalid());
                }
                if budget.reserved == budget.limit {
                    return Err(LoadFailure::budget_exhausted());
                }
            }
            let limit_override = state.budget_limit_override;
            *state = PersistState {
                budget_limit_override: limit_override,
                budget_reserved: budget.map_or(0, |budget| budget.reserved),
                budget_limit: budget.map_or(INVOCATION_BUDGET_LIMIT, |budget| budget.limit),
                ..PersistState::fresh()
            };
            let mut report = empty_report(None);
            report.budget_reserved = state.budget_reserved;
            report.budget_limit = state.budget_limit;
            report.included_deletion_epoch = budget.map_or(0, |budget| budget.deletion_epoch);
            report.deletion_epoch = report.included_deletion_epoch;
            report.included_epoch = report.included_deletion_epoch;
            report.isolation_marker = isolation_marker;
            return Ok(report);
        }

        // 有证据却没有必需的密钥:保护层故障,绝不当作「清单损坏」。
        if self.protector.key_required() {
            match self.protector.key_binding() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return Err(LoadFailure::protection()),
            }
        }

        // 有证据:必须能证明库身份与删除基线,否则隔离。
        let manifest = match self.read_manifest(None) {
            Ok(Some(manifest)) => manifest,
            Ok(None) => return Err(LoadFailure::manifest()),
            Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
            Err(_) => return Err(LoadFailure::manifest()),
        };

        // 隔离标记若绑定身份,必须与清单同库同代;跨库/降代标记是坏标记。
        if let Some(marker) = isolation_marker_record
            && !marker.legacy
            && (marker.store_id != manifest.store_id
                || marker.key_generation != manifest.key_generation)
        {
            return Err(LoadFailure {
                degraded: DegradedReason::IsolationMarkerInvalid,
                latch: BLOCK_EVIDENCE,
            });
        }

        // 密钥必须属于同一个库与同一代。
        match self.protector.key_binding() {
            Ok(Some(binding)) => {
                if binding.store_id != manifest.store_id
                    || binding.key_generation != manifest.key_generation
                {
                    return Err(LoadFailure::protection());
                }
            }
            Ok(None) => {}
            Err(_) => return Err(LoadFailure::protection()),
        }

        // 额度账本必须在任何提交之前耐久预留。缺失/损坏/回滚都视为额度
        // 不明:拒绝写入并要求换钥,绝不重置为「从头开始」。
        let budget = match self.read_budget(Some(manifest.store_id), Some(manifest.key_generation))
        {
            Ok(Some(budget)) => budget,
            Ok(None) => return Err(LoadFailure::budget_invalid()),
            Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
            Err(_) => return Err(LoadFailure::budget_invalid()),
        };
        if budget.reserved < manifest.nonce_counter
            || budget.committed_generation > manifest.commit_generation
            || budget.deletion_epoch > manifest.deletion_epoch
        {
            // 账本比已认证清单旧,或其已确认提交/删除水位比清单新:只能
            // 是回滚/篡改。
            return Err(LoadFailure::budget_invalid());
        }
        if budget.reserved > budget.limit {
            return Err(LoadFailure::budget_invalid());
        }
        if budget.reserved == budget.limit {
            return Err(LoadFailure::budget_exhausted());
        }

        let (tombstone, tombstone_generation, mut observed_counter) =
            match self.read_tombstones(&manifest) {
                Ok(Some(loaded)) => loaded,
                // 有库证据却没有墓碑:无法证明最新删除高水位下界,隔离。
                Ok(None) => {
                    return Err(LoadFailure {
                        degraded: DegradedReason::DeletionBaselineMissing,
                        latch: BLOCK_EVIDENCE,
                    });
                }
                Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
                Err(_) => {
                    return Err(LoadFailure {
                        degraded: DegradedReason::TombstonesCorrupt,
                        latch: BLOCK_EVIDENCE,
                    });
                }
            };

        let active_file = self.read_slot_file(manifest.active);
        let standby_file = self.read_slot_file(manifest.active.other());
        // 两个槽绝不可能持有同一份**密封密文**:每次封装取独立随机
        // nonce,且认证头绑定槽位;相同即重放。(恒等测试保护器不产生
        // 信封,不能据此判重。)
        if let (Ok(SlotFile::Bytes(left)), Ok(SlotFile::Bytes(right))) =
            (&active_file, &standby_file)
            && left == right
            && left.starts_with(&ENVELOPE_MAGIC)
        {
            return Err(LoadFailure::manifest());
        }
        let active_outcome = match self.classify_slot(
            manifest.active,
            active_file,
            &manifest,
            tombstone_generation,
            &mut observed_counter,
        ) {
            Ok(outcome) => outcome,
            Err(_) => SlotOutcome::Unreadable,
        };
        let standby_outcome = match self.classify_slot(
            manifest.active.other(),
            standby_file,
            &manifest,
            tombstone_generation,
            &mut observed_counter,
        ) {
            Ok(outcome) => outcome,
            Err(_) => SlotOutcome::Unreadable,
        };
        if matches!(active_outcome, SlotOutcome::ManifestRollback)
            || matches!(standby_outcome, SlotOutcome::ManifestRollback)
        {
            return Err(LoadFailure::manifest());
        }

        // 中断提交可能已经封装备份槽但尚未切换清单:该槽的预留序号必须
        // 已被额度账本覆盖,否则说明账本被回滚。
        if budget.reserved < observed_counter {
            return Err(LoadFailure::budget_invalid());
        }

        let (mut chosen, slot, recovery) = match (active_outcome, standby_outcome) {
            (SlotOutcome::Verified(state), _) => (state, Some(manifest.active), None),
            (_, SlotOutcome::Verified(state)) => (
                state,
                Some(manifest.active.other()),
                Some(RecoveryReason::ActiveSlotCorrupt),
            ),
            (SlotOutcome::Unreadable, _) | (_, SlotOutcome::Unreadable) => {
                return Err(LoadFailure::unreadable());
            }
            _ => {
                return Err(LoadFailure {
                    degraded: DegradedReason::BothSnapshotsCorrupt,
                    latch: BLOCK_EVIDENCE,
                });
            }
        };
        // 铁律落地在加载层:先把合并后的墓碑应用到事件集合,服务层再走
        // `Consolidator::restore` 重建只读索引。两层都幂等。
        chosen.tombstones.merge(&tombstone);
        chosen.apply_tombstones();
        let revision = chosen.revision;

        // 锁从读取代次一直持有到这里:提交/加载期间若清单、额度账本或
        // 墓碑代次发生漂移(绕过锁的写者),立刻拒绝,不暴露旧视图。
        let rechecked = match self.read_manifest(Some(manifest.store_id)) {
            Ok(Some(rechecked)) => rechecked,
            Ok(None) => return Err(LoadFailure::manifest()),
            Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
            Err(_) => return Err(LoadFailure::manifest()),
        };
        if rechecked.store_id != manifest.store_id
            || rechecked.key_generation != manifest.key_generation
            || rechecked.commit_generation != manifest.commit_generation
            || rechecked.nonce_counter != manifest.nonce_counter
            || rechecked.deletion_epoch != manifest.deletion_epoch
            || rechecked.active != manifest.active
        {
            return Err(LoadFailure::manifest());
        }
        match self.read_budget(Some(manifest.store_id), Some(manifest.key_generation)) {
            Ok(Some(rechecked_budget))
                if rechecked_budget.limit == budget.limit
                    && rechecked_budget.reserved == budget.reserved
                    && rechecked_budget.committed_generation == budget.committed_generation
                    && rechecked_budget.deletion_epoch == budget.deletion_epoch => {}
            Ok(_) => return Err(LoadFailure::budget_invalid()),
            Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
            Err(_) => return Err(LoadFailure::budget_invalid()),
        }
        match self.read_tombstones(&rechecked) {
            Ok(Some((_, generation, _))) if generation == tombstone_generation => {}
            Ok(_) => {
                return Err(LoadFailure {
                    degraded: DegradedReason::DeletionBaselineMissing,
                    latch: BLOCK_EVIDENCE,
                });
            }
            Err(StoreError::Io) => return Err(LoadFailure::unreadable()),
            Err(_) => {
                return Err(LoadFailure {
                    degraded: DegradedReason::TombstonesCorrupt,
                    latch: BLOCK_EVIDENCE,
                });
            }
        }

        state.loaded = true;
        state.store_id = manifest.store_id;
        state.key_generation = manifest.key_generation;
        state.commit_generation = manifest.commit_generation;
        state.tombstone_generation = tombstone_generation;
        state.deletion_epoch = manifest.deletion_epoch;
        state.budget_reserved = budget.reserved.max(observed_counter);
        state.budget_limit = budget.limit;
        self.active
            .store(slot.unwrap_or(manifest.active).code(), Ordering::Release);
        self.revision.store(revision.0, Ordering::Release);
        Ok(LoadReport {
            state: chosen,
            slot,
            revision,
            recovery,
            degraded: None,
            tombstones_loaded: true,
            budget_reserved: state.budget_reserved,
            budget_limit: state.budget_limit,
            key_generation: manifest.key_generation,
            store_generation: manifest.key_generation,
            commit_generation: manifest.commit_generation,
            included_deletion_epoch: manifest.deletion_epoch,
            deletion_epoch: manifest.deletion_epoch,
            included_epoch: manifest.deletion_epoch,
            durability: DurabilityAckLevel::ProcessCrashSafe,
            provable_level: DurabilityAckLevel::ProcessCrashSafe,
            isolation_marker,
            rollback_boundary: LOCAL_ROLLBACK_BOUNDARY,
        })
    }

    /// 原子保存一份状态(兼容旧调用方)。
    ///
    /// 旧 `save` 不携带删除代,因此**绝不重置**已确认水位:它显式沿用
    /// 内存里已知的 `deletion_epoch`。新调用方应使用
    /// [`Self::save_at`] 把本次快照实际纳入的删除代钉死。
    pub fn save(&mut self, state: &ConsolidatorState) -> Result<SaveReport, StoreError> {
        let included_epoch = self.persist_state().deletion_epoch;
        self.save_at(state, included_epoch)
    }

    /// 原子保存一份状态,并声明本次快照已纳入的删除代。
    ///
    /// 写入顺序:独立额度账本预留 → 认证墓碑 → 非当前槽快照 → 认证提交
    /// 清单 → 独立账本提交标记。账本在**任何正文加密封装之前**耐久预留
    /// `reserved + 3`,失败/中断/崩溃都已计耗;任何一步失败都不会把之前
    /// 完好的槽位覆盖掉,也绝不签发耐久 ACK。已锁存为禁写、失锁或检测到
    /// 陈旧写入时直接失败,绝不落盘。
    pub fn save_at(
        &mut self,
        state: &ConsolidatorState,
        included_epoch: u64,
    ) -> Result<SaveReport, StoreError> {
        if let Some(error) = self.blocked_error() {
            return Err(error);
        }
        if self.protector.preflight().is_err() {
            self.protection_failed.store(true, Ordering::Release);
            self.latch(BLOCK_PROTECTION);
            return Err(StoreError::Protection);
        }
        sys::ensure_dir(&self.dir)?;
        let _guard = acquire_write_lock(&self.dir)?;

        #[cfg(test)]
        let fault = self.take_test_fault();
        #[cfg(not(test))]
        let _fault = ();
        #[cfg(test)]
        let fail_directory_sync = fault.fails_directory_sync();
        #[cfg(not(test))]
        let fail_directory_sync = false;

        let mut persist = self.persist_state();
        let previous = if persist.loaded {
            // 锁内复核磁盘清单:另一会话提交过就必须拒绝陈旧写入,绝不让
            // 本进程用旧状态覆盖更新的删除结果。
            let manifest = match self.read_manifest(Some(persist.store_id)) {
                Ok(Some(manifest))
                    if manifest.store_id == persist.store_id
                        && manifest.key_generation == persist.key_generation
                        && manifest.commit_generation == persist.commit_generation =>
                {
                    manifest
                }
                _ => {
                    self.latch(BLOCK_EVIDENCE);
                    return Err(StoreError::Disabled);
                }
            };
            // 锁内重读调用额度账本:比内存/清单旧即回滚,超出上限即耗尽。
            let budget =
                match self.read_budget(Some(persist.store_id), Some(persist.key_generation)) {
                    Ok(Some(budget)) => budget,
                    Ok(None) => {
                        self.latch(BLOCK_BUDGET);
                        return Err(StoreError::KeyRotationRequired);
                    }
                    Err(StoreError::Io) => {
                        self.latch(BLOCK_EVIDENCE);
                        return Err(StoreError::Io);
                    }
                    Err(_) => {
                        self.latch(BLOCK_BUDGET);
                        return Err(StoreError::KeyRotationRequired);
                    }
                };
            if budget.reserved < manifest.nonce_counter
                || budget.reserved < persist.budget_reserved
                || budget.reserved > budget.limit
                || budget.committed_generation > manifest.commit_generation
                || budget.deletion_epoch > manifest.deletion_epoch
            {
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
            if budget.reserved == budget.limit {
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
            if included_epoch < persist.deletion_epoch || included_epoch < manifest.deletion_epoch {
                // 旧 save / 旧调用方绝不能把已确认删除水位写回旧值。
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
            persist.budget_reserved = budget.reserved;
            persist.budget_limit = budget.limit;
            // 提交前复核删除基线:磁盘墓碑必须正是本次状态已经采纳的那一代。
            // 否则说明另一会话(或中断的提交)推进过删除,绝不能写出更旧的
            // 墓碑让已删内容复活。
            let baseline_matches = matches!(
                self.read_tombstones(&manifest),
                Ok(Some((_, generation, _))) if generation == persist.tombstone_generation
            );
            if !baseline_matches {
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
            Some(manifest)
        } else {
            if evidence_present(&self.dir)? {
                // 未加载却已有库证据:调用方状态不完整,绝不允许覆盖旧库。
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
            // 首建中断可能已经留下密钥/额度账本。先确认既有密钥与账本
            // 是否同库同代:既有密钥缺账、旧不明额度或降代都只能只读待
            // 换钥,绝不新建零账或空库冒充。
            let existing_key = match self.protector.key_binding() {
                Ok(binding) => binding,
                Err(_) => {
                    self.latch(BLOCK_PROTECTION);
                    return Err(StoreError::Protection);
                }
            };
            let existing_budget = match self.read_budget(
                existing_key.map(|binding| binding.store_id),
                existing_key.map(|binding| binding.key_generation),
            ) {
                Ok(Some(budget)) => Some(budget),
                Ok(None) => None,
                Err(StoreError::Io) => {
                    self.latch(BLOCK_EVIDENCE);
                    return Err(StoreError::Io);
                }
                Err(_) => {
                    self.latch(BLOCK_BUDGET);
                    return Err(StoreError::KeyRotationRequired);
                }
            };
            if existing_key.is_some() && existing_budget.is_none() {
                // 生产密钥已存在却没有已认证账本:绝不补写零账重置额度。
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
            if self.protector.key_required()
                && existing_key.is_none()
                && existing_budget.is_some_and(|budget| budget.reserved > 0)
            {
                // 账本已有预留却没有生产密钥:密钥丢失,绝不新建密钥冒充。
                self.latch(BLOCK_PROTECTION);
                return Err(StoreError::KeyRotationRequired);
            }
            if let (Some(binding), Some(budget)) = (existing_key, existing_budget) {
                if budget.store_id != binding.store_id
                    || budget.key_generation != binding.key_generation
                {
                    self.latch(BLOCK_PROTECTION);
                    return Err(StoreError::KeyRotationRequired);
                }
            }
            let (proposed, generation) = existing_budget.map_or_else(
                || Ok::<_, StoreError>((random_store_id()?, 1)),
                |budget| Ok((budget.store_id, budget.key_generation)),
            )?;
            let limit = persist.budget_limit_override.unwrap_or_else(|| {
                existing_budget.map_or(INVOCATION_BUDGET_LIMIT, |budget| budget.limit)
            });
            if limit == 0 || limit > INVOCATION_BUDGET_LIMIT {
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
            // 生产密钥启用之前先发布/复核已认证零账:先账本,后密钥。
            let zero_budget = match existing_budget {
                Some(budget) => budget,
                None => {
                    #[cfg(test)]
                    if fault == TestFault::StopBeforeFirstLedgerPublication {
                        self.latch(BLOCK_EVIDENCE);
                        return Err(StoreError::Io);
                    }
                    let zero = match self.publish_zero_ledger_if_absent(
                        proposed,
                        generation,
                        limit,
                        fail_directory_sync,
                    ) {
                        Ok(zero) => zero,
                        Err(error) => {
                            self.latch(if error == StoreError::KeyRotationRequired {
                                BLOCK_BUDGET
                            } else {
                                BLOCK_EVIDENCE
                            });
                            return Err(error);
                        }
                    };
                    #[cfg(test)]
                    if fault == TestFault::StopAfterFirstLedgerPublication {
                        self.latch(BLOCK_EVIDENCE);
                        return Err(StoreError::Io);
                    }
                    zero
                }
            };
            if zero_budget.committed_generation > 0 {
                // 没有清单却已有确认提交水位:证据被删/回滚。
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
            if zero_budget.reserved > zero_budget.limit {
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
            if zero_budget.reserved == zero_budget.limit {
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
            // 账本已就位后才允许创建/采纳生产密钥,并再次钉死同库同代。
            let binding = self.protector.initialize_key(proposed, generation)?;
            if zero_budget.store_id != binding.store_id
                || zero_budget.key_generation != binding.key_generation
            {
                // 额度账本与主密钥不是同一库/同一代:绝不能覆盖或换钥。
                self.latch(BLOCK_PROTECTION);
                return Err(StoreError::KeyRotationRequired);
            }
            persist.store_id = binding.store_id;
            persist.key_generation = binding.key_generation;
            persist.commit_generation = 0;
            persist.tombstone_generation = 0;
            persist.deletion_epoch = zero_budget.deletion_epoch;
            persist.budget_reserved = zero_budget.reserved;
            persist.budget_limit = zero_budget.limit;
            persist.loaded = true;
            None
        };

        // 旧 save / 新 save_at 都不得重置已确认删除水位。
        if included_epoch < persist.deletion_epoch {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Disabled);
        }
        // 调用额度在**任何加密封装之前**耐久预留。额度耗尽或账本不明时
        // 绝不写盘,并明确要求换钥。
        // 调用额度上限以已认证账本为准;测试覆盖只在首次发布零账时生效,
        // 绝不允许在已签名账本之外放宽上限。
        let limit = persist.budget_limit;
        if limit == 0 || limit > INVOCATION_BUDGET_LIMIT {
            self.latch(BLOCK_BUDGET);
            return Err(StoreError::KeyRotationRequired);
        }
        let base = persist.budget_reserved;
        let reserved = match base.checked_add(INVOCATIONS_PER_COMMIT) {
            Some(reserved) => reserved,
            None => {
                self.latch(BLOCK_BUDGET);
                return Err(StoreError::KeyRotationRequired);
            }
        };
        if reserved > limit {
            self.latch(BLOCK_BUDGET);
            self.protection_failed.store(true, Ordering::Release);
            return Err(StoreError::KeyRotationRequired);
        }

        let budget = InvocationBudget {
            store_id: persist.store_id,
            key_generation: persist.key_generation,
            limit,
            reserved,
            committed_generation: persist.commit_generation,
            // 预留阶段只保留上一已确认删除代;只有末账成功后才推进。
            deletion_epoch: persist.deletion_epoch,
        };
        let budget_sealed = match self.seal_budget(&budget) {
            Ok(sealed) => sealed,
            Err(error) => return Err(self.note_seal_failure(error)),
        };
        let budget_ack = match write_atomically(
            &self.dir.join(BUDGET_FILE),
            &budget_sealed,
            fail_directory_sync,
        ) {
            Ok(ack) => ack,
            Err(error) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(error);
            }
        };
        // 预留未证明所需耐久(例如目录不支持刷写,只能证明进程崩溃安全)
        // 时拒绝生产正文封装;这次预留已计耗,绝不退款。
        #[cfg(test)]
        let budget_ack = if fault == TestFault::UnprovenReservationDurability {
            DurabilityAckLevel::ProcessCrashSafe
        } else {
            budget_ack
        };
        if !budget_ack.is_power_loss_verified() {
            persist.budget_reserved = reserved;
            persist.budget_limit = limit;
            self.latch(BLOCK_BUDGET);
            return Err(StoreError::Io);
        }
        // 锁内回读并逐字段复核 `reserved + 3`,然后才允许正文封装。
        if let Err(error) = self.verify_budget_record(&budget) {
            persist.budget_reserved = reserved;
            persist.budget_limit = limit;
            self.latch(BLOCK_BUDGET);
            return Err(match error {
                StoreError::Io => StoreError::Io,
                _ => StoreError::KeyRotationRequired,
            });
        }
        // 预留已落盘:即使后续失败/中断,这次额度也已计耗。
        persist.budget_reserved = reserved;
        persist.budget_limit = limit;
        let mut durability = budget_ack;

        #[cfg(test)]
        if fault == TestFault::StopAfterBudgetReservation {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }

        // 预留之后、正文封装之前再做一次锁内代次复核:外部绕过锁推进
        // 清单/账本时立刻拒绝,绝不把本轮封装写进漂移后的库。
        if let Some(previous_manifest) = previous.as_ref() {
            let current = match self.read_manifest(Some(persist.store_id)) {
                Ok(Some(current)) => current,
                Ok(None) => {
                    self.latch(BLOCK_EVIDENCE);
                    return Err(StoreError::Disabled);
                }
                Err(StoreError::Io) => return Err(StoreError::Io),
                Err(_) => {
                    self.latch(BLOCK_EVIDENCE);
                    return Err(StoreError::Disabled);
                }
            };
            if current.commit_generation != previous_manifest.commit_generation
                || current.nonce_counter != previous_manifest.nonce_counter
            {
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
            match self.read_budget(Some(persist.store_id), Some(persist.key_generation)) {
                Ok(Some(current_budget))
                    if current_budget == budget
                        && current_budget.committed_generation
                            == previous_manifest.commit_generation => {}
                _ => {
                    self.latch(BLOCK_EVIDENCE);
                    return Err(StoreError::Disabled);
                }
            }
        } else if evidence_present(&self.dir)? {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Disabled);
        }

        let commit_generation = persist.commit_generation.saturating_add(1);
        let target = self.active_slot().other();
        let store_id = persist.store_id;
        let key_generation = persist.key_generation;
        let ctx_base = |scope: ProtectionScope, slot: Option<Slot>, counter: u64| EnvelopeContext {
            store_id,
            key_generation,
            commit_generation,
            nonce_counter: counter,
            scope,
            slot,
        };

        // 先封装、后落盘:封装失败时磁盘上不会有任何半成品。
        // 每次正文调用前都回读独立账本,证明 `reserved + 3` 已耐久发布。
        #[cfg(test)]
        if fault == TestFault::StopBeforeTombstoneSeal {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }
        if let Err(error) = self.verify_budget_record(&budget) {
            self.latch(BLOCK_BUDGET);
            return Err(match error {
                StoreError::Io => StoreError::Io,
                _ => StoreError::KeyRotationRequired,
            });
        }
        let mut tombstone_plain = snapshot::encode_tombstones(&state.tombstones);
        let tombstone_sealed = match self.protector.seal_bound(
            &ctx_base(ProtectionScope::Tombstones, None, base + 1),
            &tombstone_plain,
        ) {
            Ok(sealed) => sealed,
            Err(error) => {
                zeroize(&mut tombstone_plain);
                return Err(self.note_seal_failure(error));
            }
        };
        zeroize(&mut tombstone_plain);
        #[cfg(test)]
        if fault == TestFault::StopAfterTombstoneSeal {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }

        #[cfg(test)]
        if fault == TestFault::StopBeforeSnapshotSeal {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }
        if let Err(error) = self.verify_budget_record(&budget) {
            self.latch(BLOCK_BUDGET);
            return Err(match error {
                StoreError::Io => StoreError::Io,
                _ => StoreError::KeyRotationRequired,
            });
        }
        let mut snapshot_plain = snapshot::encode_snapshot(state);
        let snapshot_sealed = match self.protector.seal_bound(
            &ctx_base(ProtectionScope::Snapshot, Some(target), base + 2),
            &snapshot_plain,
        ) {
            Ok(sealed) => sealed,
            Err(error) => {
                zeroize(&mut snapshot_plain);
                return Err(self.note_seal_failure(error));
            }
        };
        zeroize(&mut snapshot_plain);
        #[cfg(test)]
        if fault == TestFault::StopAfterSnapshotSeal {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }

        let snapshot_len =
            u32::try_from(snapshot_sealed.len()).map_err(|_| StoreError::Protection)?;
        let tombstone_len =
            u32::try_from(tombstone_sealed.len()).map_err(|_| StoreError::Protection)?;
        let active_record = SlotRecord {
            present: true,
            slot: target,
            revision: state.revision,
            commit_generation,
            len: snapshot_len,
            digest: sha256::digest(&snapshot_sealed),
        };
        let standby_record = previous
            .as_ref()
            .map(|manifest| *manifest.record(target.other()))
            .unwrap_or_else(|| SlotRecord::absent(target.other()));
        let mut records = [SlotRecord::absent(Slot::A), SlotRecord::absent(Slot::B)];
        records[target.index()] = active_record;
        records[target.other().index()] = standby_record;

        let manifest = Manifest {
            store_id: persist.store_id,
            key_generation: persist.key_generation,
            commit_generation,
            nonce_counter: reserved,
            revision: state.revision,
            tombstone_generation: commit_generation,
            tombstone_len,
            tombstone_digest: sha256::digest(&tombstone_sealed),
            tombstone_high_water: deletion_high_water(&state.tombstones),
            tombstone_revocations: u32::try_from(state.tombstones.revoked_commits().len())
                .unwrap_or(u32::MAX),
            deletion_epoch: included_epoch,
            active: target,
            records,
        };
        #[cfg(test)]
        if fault == TestFault::StopBeforeManifestSeal {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }
        if let Err(error) = self.verify_budget_record(&budget) {
            self.latch(BLOCK_BUDGET);
            return Err(match error {
                StoreError::Io => StoreError::Io,
                _ => StoreError::KeyRotationRequired,
            });
        }
        let mut manifest_plain = manifest.encode();
        let manifest_sealed = match self.protector.seal_bound(
            &ctx_base(ProtectionScope::Manifest, None, reserved),
            &manifest_plain,
        ) {
            Ok(sealed) => sealed,
            Err(error) => {
                zeroize(&mut manifest_plain);
                return Err(self.note_seal_failure(error));
            }
        };
        zeroize(&mut manifest_plain);
        #[cfg(test)]
        if fault == TestFault::StopAfterManifestSeal {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }

        // ① 单调删除墓碑日志。
        match write_atomically(
            &self.dir.join(TOMBSTONES_FILE),
            &tombstone_sealed,
            fail_directory_sync,
        ) {
            Ok(ack) => durability = durability.min(ack),
            Err(error) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(error);
            }
        }
        #[cfg(test)]
        if fault == TestFault::StopAfterTombstoneWrite {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }
        // ② 非当前槽快照。
        match write_atomically(
            &self.dir.join(target.file_name()),
            &snapshot_sealed,
            fail_directory_sync,
        ) {
            Ok(ack) => durability = durability.min(ack),
            Err(error) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(error);
            }
        }
        #[cfg(test)]
        if fault == TestFault::StopAfterSnapshotWrite {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }
        // ③ 最后原子切换认证提交清单。
        match write_atomically(
            &self.dir.join(METADATA_FILE),
            &manifest_sealed,
            fail_directory_sync,
        ) {
            Ok(ack) => durability = durability.min(ack),
            Err(error) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(error);
            }
        }
        #[cfg(test)]
        if fault == TestFault::StopAfterManifestWrite {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }

        #[cfg(test)]
        if fault == TestFault::DriftAfterBudgetReservation {
            // 在清单已写出、提交水位尚未落盘时模拟外部写者绕过锁改清单。
            self.inject_manifest_drift_for_test()?;
        }

        // ④ 记录已确认提交水位与已纳入删除代。该写失败时清单可能已经
        // 切换,但本进程绝不返回成功 ACK;下次加载可按「清单比水位新一代」
        // 安全恢复。提交标记更新不再消耗正文调用。
        let committed_budget = InvocationBudget {
            committed_generation: commit_generation,
            deletion_epoch: included_epoch,
            ..budget
        };
        #[cfg(test)]
        if fault == TestFault::FinalLedgerFailure {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Io);
        }
        let committed_sealed = match self.seal_budget(&committed_budget) {
            Ok(sealed) => sealed,
            Err(error) => return Err(self.note_seal_failure(error)),
        };
        match write_atomically(
            &self.dir.join(BUDGET_FILE),
            &committed_sealed,
            fail_directory_sync,
        ) {
            Ok(ack) => durability = durability.min(ack),
            Err(error) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(error);
            }
        }

        // 提交后锁内最终复核:清单、额度账本、墓碑必须正是本次写入的代次。
        // 任何漂移都不返回成功 ACK。
        let check = match self.read_manifest(Some(store_id)) {
            Ok(Some(check)) => check,
            Ok(None) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
            Err(StoreError::Io) => return Err(StoreError::Io),
            Err(_) => {
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
        };
        if check.store_id != store_id
            || check.key_generation != key_generation
            || check.commit_generation != commit_generation
            || check.nonce_counter != reserved
            || check.deletion_epoch != included_epoch
            || check.active != target
        {
            self.latch(BLOCK_EVIDENCE);
            return Err(StoreError::Disabled);
        }
        match self.read_budget(Some(store_id), Some(key_generation)) {
            Ok(Some(check_budget)) if check_budget == committed_budget => {}
            _ => {
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
        }
        match self.read_tombstones(&check) {
            Ok(Some((_, generation, _))) if generation == commit_generation => {}
            _ => {
                self.latch(BLOCK_EVIDENCE);
                return Err(StoreError::Disabled);
            }
        }

        persist.commit_generation = commit_generation;
        persist.tombstone_generation = commit_generation;
        persist.deletion_epoch = included_epoch;
        persist.budget_reserved = reserved;
        persist.budget_limit = limit;
        drop(persist);
        self.active.store(target.code(), Ordering::Release);
        self.revision.store(state.revision.0, Ordering::Release);
        self.writes = self.writes.saturating_add(1);
        Ok(SaveReport {
            slot: target,
            revision: state.revision,
            bytes: snapshot_sealed.len(),
            durability,
            budget_reserved: reserved,
            budget_limit: limit,
            key_generation,
            store_generation: key_generation,
            commit_generation,
            included_deletion_epoch: included_epoch,
            deletion_epoch: included_epoch,
            included_epoch,
            provable_level: durability,
            rollback_boundary: LOCAL_ROLLBACK_BOUNDARY,
        })
    }

    fn note_seal_failure(&self, error: StoreError) -> StoreError {
        if error.is_protection() {
            self.protection_failed.store(true, Ordering::Release);
            self.latch(BLOCK_PROTECTION);
        }
        error
    }

    fn persist_state(&self) -> std::sync::MutexGuard<'_, PersistState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn latch(&self, kind: u8) {
        let _ =
            self.blocked
                .compare_exchange(BLOCK_NONE, kind, Ordering::AcqRel, Ordering::Acquire);
    }

    fn blocked_error(&self) -> Option<StoreError> {
        match self.blocked.load(Ordering::Acquire) {
            BLOCK_PROTECTION => Some(StoreError::Protection),
            BLOCK_EVIDENCE => Some(StoreError::Disabled),
            BLOCK_BUDGET => Some(StoreError::KeyRotationRequired),
            _ => None,
        }
    }

    #[cfg(test)]
    fn take_test_fault(&self) -> TestFault {
        std::mem::take(
            &mut *self
                .faults
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    /// 用**独立**账本封装写入版本化额度记录。
    ///
    /// 绝不调用正文 `seal_bound`:账本不占用三次正文额度,Windows 上由
    /// DPAPI 独立保护,测试/非 Windows 使用独立版本化完整性记录。
    fn seal_budget(&self, budget: &InvocationBudget) -> Result<Vec<u8>, StoreError> {
        let mut plain = budget.encode();
        let sealed = self.protector.seal_ledger(&plain);
        zeroize(&mut plain);
        sealed
    }

    /// 读取并校验调用额度账本。
    ///
    /// 账本没有个人正文;缺失在首建路径由调用方区分,已有库证据时缺失
    /// 一律视为额度不明。只接受当前的版本化独立记录,旧格式一律拒绝。
    fn read_budget(
        &self,
        expected_store: Option<[u8; STORE_ID_LEN]>,
        expected_key: Option<u64>,
    ) -> Result<Option<InvocationBudget>, StoreError> {
        let bytes = match bounded_read(&self.dir.join(BUDGET_FILE), BUDGET_MAX_BYTES)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let mut plain = self.protector.open_ledger(&bytes).map_err(corruption)?;
        let budget = InvocationBudget::decode(&plain);
        zeroize(&mut plain);
        let budget = budget?;
        if let Some(store) = expected_store
            && budget.store_id != store
        {
            return Err(StoreError::Decode);
        }
        if let Some(key) = expected_key
            && budget.key_generation != key
        {
            return Err(StoreError::Decode);
        }
        Ok(Some(budget))
    }

    /// 锁内回读并逐字段比对刚发布的额度预留。
    ///
    /// 只有账本确实等于 `reserved + 3` 且身份/上限/已确认代/删除代全部
    /// 一致时,才允许开始三次正文封装。
    fn verify_budget_record(&self, expected: &InvocationBudget) -> Result<(), StoreError> {
        match self.read_budget(Some(expected.store_id), Some(expected.key_generation)) {
            Ok(Some(actual)) if actual == *expected => Ok(()),
            Ok(_) => Err(StoreError::Decode),
            Err(StoreError::Io) => Err(StoreError::Io),
            Err(_) => Err(StoreError::Decode),
        }
    }

    /// 首建密钥前发布/复核已认证零账。
    ///
    /// 绝不在没有已认证零账的情况下启用生产密钥;已有账本必须与拟用
    /// 库身份/密钥代一致,且不能被本函数静默重写。
    fn publish_zero_ledger_if_absent(
        &self,
        store_id: [u8; STORE_ID_LEN],
        key_generation: u64,
        limit: u64,
        fail_directory_sync: bool,
    ) -> Result<InvocationBudget, StoreError> {
        match self.read_budget(None, None) {
            Ok(Some(existing)) => {
                if existing.store_id != store_id
                    || existing.key_generation != key_generation
                    || existing.limit != limit
                    || existing.reserved != 0
                    || existing.committed_generation != 0
                    || existing.deletion_epoch != 0
                {
                    return Err(StoreError::KeyRotationRequired);
                }
                Ok(existing)
            }
            Ok(None) => {
                let zero = InvocationBudget {
                    store_id,
                    key_generation,
                    limit,
                    reserved: 0,
                    committed_generation: 0,
                    deletion_epoch: 0,
                };
                let sealed = self.seal_budget(&zero)?;
                let ack =
                    write_atomically(&self.dir.join(BUDGET_FILE), &sealed, fail_directory_sync)?;
                if !ack.is_power_loss_verified() {
                    return Err(StoreError::Io);
                }
                self.verify_budget_record(&zero)?;
                Ok(zero)
            }
            Err(StoreError::Io) => Err(StoreError::Io),
            Err(_) => Err(StoreError::KeyRotationRequired),
        }
    }

    /// 隔离标记内部读取:调用方必须已持有跨会话排他锁。
    fn read_isolation_marker_locked(&self) -> Result<Option<IsolationMarker>, StoreError> {
        let bytes = match bounded_read(
            &self.dir.join(ISOLATION_MARKER_FILE),
            ISOLATION_MARKER_MAX_BYTES,
        )? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let marker = decode_isolation_marker(&bytes)?;
        let state = self.persist_state();
        if state.loaded && !marker.legacy {
            if marker.store_id != state.store_id || marker.key_generation != state.key_generation {
                return Err(StoreError::Decode);
            }
        }
        Ok(Some(marker))
    }

    /// 测试专用:在锁内模拟绕过锁的写者推进清单代次。
    #[cfg(test)]
    fn inject_manifest_drift_for_test(&self) -> Result<(), StoreError> {
        let mut manifest = self.read_manifest(None)?.ok_or(StoreError::Io)?;
        manifest.commit_generation = manifest.commit_generation.saturating_add(1);
        manifest.tombstone_generation = manifest.commit_generation;
        manifest.nonce_counter = manifest
            .nonce_counter
            .saturating_add(INVOCATIONS_PER_COMMIT);
        let mut plain = manifest.encode();
        let ctx = EnvelopeContext {
            store_id: manifest.store_id,
            key_generation: manifest.key_generation,
            commit_generation: manifest.commit_generation,
            nonce_counter: manifest.nonce_counter,
            scope: ProtectionScope::Manifest,
            slot: None,
        };
        let sealed = self.protector.seal_bound(&ctx, &plain);
        zeroize(&mut plain);
        let sealed = sealed?;
        write_atomically(&self.dir.join(METADATA_FILE), &sealed, false)?;
        Ok(())
    }

    fn read_manifest(
        &self,
        expected_store: Option<[u8; STORE_ID_LEN]>,
    ) -> Result<Option<Manifest>, StoreError> {
        let bytes = match bounded_read(&self.dir.join(METADATA_FILE), MANIFEST_MAX_BYTES)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let expectation = EnvelopeExpectation {
            store_id: expected_store,
            key_generation: None,
            scope: ProtectionScope::Manifest,
            slot: None,
        };
        let mut opened = self
            .protector
            .open_bound(&expectation, &bytes)
            .map_err(corruption)?;
        let manifest = Manifest::decode(&opened.payload);
        // 序列化解码后立即擦除明文缓冲;认证头上下文已复制成值。
        opened.zeroize_payload();
        let manifest = manifest?;
        if opened.authenticated {
            if opened.context.store_id != manifest.store_id {
                return Err(StoreError::Decode);
            }
            if opened.context.key_generation != manifest.key_generation {
                return Err(StoreError::Decode);
            }
            if opened.context.commit_generation != manifest.commit_generation {
                return Err(StoreError::Decode);
            }
            if opened.context.nonce_counter != manifest.nonce_counter {
                return Err(StoreError::Decode);
            }
        }
        Ok(Some(manifest))
    }

    /// 读取认证墓碑,返回解码结果与其提交代次。
    ///
    /// 提交顺序是「墓碑 → 快照 → 清单」:清单切换前崩溃时,磁盘上的墓碑
    /// 会比清单**新**。删除只增不减,所以更新的认证墓碑永远是安全的上界;
    /// 比清单**旧**的墓碑则只可能是回滚,必须隔离。
    fn read_tombstones(
        &self,
        manifest: &Manifest,
    ) -> Result<Option<(Tombstones, u64, u64)>, StoreError> {
        let path = self.dir.join(TOMBSTONES_FILE);
        let bytes = match bounded_read(&path, ENVELOPE_MAX_SEALED)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let expectation = EnvelopeExpectation {
            store_id: Some(manifest.store_id),
            key_generation: Some(manifest.key_generation),
            scope: ProtectionScope::Tombstones,
            slot: None,
        };
        let mut opened = self
            .protector
            .open_bound(&expectation, &bytes)
            .map_err(corruption)?;
        let context = opened.context;
        let authenticated = opened.authenticated;
        let generation = if authenticated {
            let generation = opened.context.commit_generation;
            if generation < manifest.tombstone_generation {
                // 删除基线回滚:隔离。
                return Err(StoreError::Decode);
            }
            generation
        } else {
            manifest.tombstone_generation
        };
        let matches_manifest = generation == manifest.tombstone_generation;
        if matches_manifest
            && (bytes.len() != manifest.tombstone_len as usize
                || sha256::digest(&bytes) != manifest.tombstone_digest)
        {
            return Err(StoreError::Decode);
        }
        let tombstones = snapshot::decode_tombstones(&opened.payload);
        // 无论解码成败都擦除明文临时缓冲。
        opened.zeroize_payload();
        let tombstones = tombstones.map_err(|_| StoreError::Decode)?;
        if matches_manifest
            && (deletion_high_water(&tombstones) != manifest.tombstone_high_water
                || u32::try_from(tombstones.revoked_commits().len()).unwrap_or(u32::MAX)
                    != manifest.tombstone_revocations)
        {
            return Err(StoreError::Decode);
        }
        Ok(Some((
            tombstones,
            generation,
            if authenticated {
                context.nonce_counter
            } else {
                0
            },
        )))
    }

    fn read_slot_file(&self, slot: Slot) -> Result<SlotFile, StoreError> {
        Ok(
            match bounded_read(&self.dir.join(slot.file_name()), ENVELOPE_MAX_SEALED)? {
                Some(bytes) => SlotFile::Bytes(bytes),
                None => SlotFile::Missing,
            },
        )
    }

    /// 解释一份槽文件:只有「清单声明过、长度/摘要/代次全对」才可信。
    fn classify_slot(
        &self,
        slot: Slot,
        file: Result<SlotFile, StoreError>,
        manifest: &Manifest,
        tombstone_generation: u64,
        observed_counter: &mut u64,
    ) -> Result<SlotOutcome, StoreError> {
        let bytes = match file {
            Ok(SlotFile::Missing) => return Ok(SlotOutcome::Missing),
            Ok(SlotFile::Bytes(bytes)) => bytes,
            Err(StoreError::Io) => return Err(StoreError::Io),
            // 形状不对(目录占位/超大/非普通文件):该槽不可信。
            Err(_) => return Ok(SlotOutcome::Corrupt),
        };
        let expectation = EnvelopeExpectation {
            store_id: Some(manifest.store_id),
            key_generation: Some(manifest.key_generation),
            scope: ProtectionScope::Snapshot,
            slot: Some(slot),
        };
        // 先解认证头:绑定含 store_id/key_generation/槽位/代次。解不开就是
        // 该槽损坏,不是全局保护失败——预检已经证明密钥可用。
        let record = manifest.record(slot);
        let mut opened = match self.protector.open_bound(&expectation, &bytes) {
            Ok(opened) => opened,
            Err(_) => {
                // 清单没声明、又解不开的槽文件:合法的提交中断只会留下
                // 认证通过的新快照,绝不会留下坏密文。只可能是篡改/回滚。
                return Ok(if record.present {
                    SlotOutcome::Corrupt
                } else {
                    SlotOutcome::ManifestRollback
                });
            }
        };
        if opened.authenticated {
            // 未切换清单的中断提交也预留过调用额度,必须计入账本高水位。
            *observed_counter = (*observed_counter).max(opened.context.nonce_counter);
        }
        let generation = opened.context.commit_generation;
        if !record.present {
            // 清单没声明的槽文件(提交在清单切换前中断)。
            if opened.authenticated && generation > manifest.commit_generation {
                if generation > tombstone_generation {
                    // 比任何已落盘墓碑都新:违反提交顺序,只可能是篡改/回滚。
                    return Ok(SlotOutcome::ManifestRollback);
                }
                // 墓碑已覆盖该代的全部删除:忽略这份未切换清单的快照,
                // 由更新的墓碑保证不复活已删内容。
                return Ok(SlotOutcome::Corrupt);
            }
            return Ok(SlotOutcome::Corrupt);
        }
        if opened.authenticated && generation > manifest.commit_generation {
            // 声明过的槽比清单新:清单被回滚。
            return Ok(SlotOutcome::ManifestRollback);
        }
        if bytes.len() != record.len as usize || sha256::digest(&bytes) != record.digest {
            return Ok(SlotOutcome::Corrupt);
        }
        if opened.authenticated && generation != record.commit_generation {
            return Ok(SlotOutcome::Corrupt);
        }
        let decoded = snapshot::decode_snapshot(&opened.payload);
        opened.zeroize_payload();
        let decoded = decoded.map_err(|_| StoreError::Decode)?;
        let state = decoded.into_state();
        if state.revision != record.revision {
            return Ok(SlotOutcome::Corrupt);
        }
        Ok(SlotOutcome::Verified(state))
    }
}

/// 槽文件内容。
enum SlotFile {
    Missing,
    Bytes(Vec<u8>),
}

/// 读槽结果。区分「损坏可回退」「清单被回滚(隔离)」与「读取失败」。
enum SlotOutcome {
    Verified(ConsolidatorState),
    Corrupt,
    ManifestRollback,
    Missing,
    Unreadable,
}

/// 加载失败:降级原因 + 锁存类别。
struct LoadFailure {
    degraded: DegradedReason,
    latch: u8,
}

impl LoadFailure {
    fn protection() -> Self {
        Self {
            degraded: DegradedReason::ProtectionUnavailable,
            latch: BLOCK_PROTECTION,
        }
    }

    fn unreadable() -> Self {
        Self {
            degraded: DegradedReason::StorageUnreadable,
            latch: BLOCK_EVIDENCE,
        }
    }

    fn manifest() -> Self {
        Self {
            degraded: DegradedReason::CommitManifestInvalid,
            latch: BLOCK_EVIDENCE,
        }
    }

    fn budget_invalid() -> Self {
        Self {
            degraded: DegradedReason::InvocationBudgetInvalid,
            latch: BLOCK_BUDGET,
        }
    }

    fn budget_exhausted() -> Self {
        Self {
            degraded: DegradedReason::InvocationBudgetExhausted,
            latch: BLOCK_BUDGET,
        }
    }
}

/// 把 AEAD 拒绝折叠成「工件损坏」:预检已证明密钥可用,单文件认证失败
/// 只说明这一份文件坏了(或被篡改),不是全局保护层不可用。
fn corruption(error: StoreError) -> StoreError {
    match error {
        StoreError::Io => StoreError::Io,
        _ => StoreError::Decode,
    }
}

fn empty_report(degraded: Option<DegradedReason>) -> LoadReport {
    LoadReport {
        state: ConsolidatorState::default(),
        slot: None,
        revision: MemoryRevision(0),
        recovery: None,
        degraded,
        tombstones_loaded: false,
        budget_reserved: 0,
        budget_limit: 0,
        key_generation: 0,
        store_generation: 0,
        commit_generation: 0,
        included_deletion_epoch: 0,
        deletion_epoch: 0,
        included_epoch: 0,
        durability: DurabilityAckLevel::MemoryOnlyUnverified,
        provable_level: DurabilityAckLevel::MemoryOnlyUnverified,
        isolation_marker: false,
        rollback_boundary: LOCAL_ROLLBACK_BOUNDARY,
    }
}

/// 一个槽位在认证提交清单里的记录。
#[derive(Clone, Copy, Debug)]
struct SlotRecord {
    present: bool,
    slot: Slot,
    revision: MemoryRevision,
    commit_generation: u64,
    len: u32,
    digest: [u8; DIGEST_LEN],
}

impl SlotRecord {
    fn absent(slot: Slot) -> Self {
        Self {
            present: false,
            slot,
            revision: MemoryRevision(0),
            commit_generation: 0,
            len: 0,
            digest: [0u8; DIGEST_LEN],
        }
    }
}

/// 认证提交清单:钉住双槽与删除基线的新鲜性。
#[derive(Clone, Debug)]
struct Manifest {
    store_id: [u8; STORE_ID_LEN],
    key_generation: u64,
    commit_generation: u64,
    /// 历史字段名;值为该代提交的调用额度预留序号(不是 nonce 值)。
    nonce_counter: u64,
    revision: MemoryRevision,
    tombstone_generation: u64,
    tombstone_len: u32,
    tombstone_digest: [u8; DIGEST_LEN],
    tombstone_high_water: u64,
    tombstone_revocations: u32,
    /// 本代快照实际纳入的删除代。
    deletion_epoch: u64,
    active: Slot,
    records: [SlotRecord; 2],
}

impl Manifest {
    fn record(&self, slot: Slot) -> &SlotRecord {
        &self.records[slot.index()]
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(&MANIFEST_MAGIC);
        bytes.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&self.store_id);
        bytes.extend_from_slice(&self.key_generation.to_le_bytes());
        bytes.extend_from_slice(&self.commit_generation.to_le_bytes());
        bytes.extend_from_slice(&self.nonce_counter.to_le_bytes());
        bytes.extend_from_slice(&self.revision.0.to_le_bytes());
        bytes.extend_from_slice(&self.tombstone_generation.to_le_bytes());
        bytes.extend_from_slice(&self.tombstone_len.to_le_bytes());
        bytes.extend_from_slice(&self.tombstone_digest);
        bytes.extend_from_slice(&self.tombstone_high_water.to_le_bytes());
        bytes.extend_from_slice(&self.tombstone_revocations.to_le_bytes());
        bytes.extend_from_slice(&self.deletion_epoch.to_le_bytes());
        bytes.push(self.active.code());
        bytes.push(0);
        for record in &self.records {
            bytes.push(u8::from(record.present));
            bytes.push(record.slot.code());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&record.revision.0.to_le_bytes());
            bytes.extend_from_slice(&record.commit_generation.to_le_bytes());
            bytes.extend_from_slice(&record.len.to_le_bytes());
            bytes.extend_from_slice(&record.digest);
        }
        let checksum = snapshot::checksum64(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len()
            < 8 + 2 + 2 + 16 + 8 + 8 + 8 + 8 + 8 + 4 + DIGEST_LEN + 8 + 4 + 8 + 2 + 2 * 56 + 8
        {
            return Err(StoreError::Decode);
        }
        if bytes[..8] != MANIFEST_MAGIC {
            return Err(StoreError::Decode);
        }
        if u16::from_le_bytes([bytes[8], bytes[9]]) != MANIFEST_VERSION {
            return Err(StoreError::Decode);
        }
        if u16::from_le_bytes([bytes[10], bytes[11]]) != 0 {
            return Err(StoreError::Decode);
        }
        let body = &bytes[..bytes.len() - 8];
        let checksum = u64::from_le_bytes(
            bytes[bytes.len() - 8..]
                .try_into()
                .map_err(|_| StoreError::Decode)?,
        );
        if snapshot::checksum64(body) != checksum {
            return Err(StoreError::Decode);
        }
        let mut cursor = Cursor::new(body);
        cursor.skip(12)?;
        let mut store_id = [0u8; STORE_ID_LEN];
        store_id.copy_from_slice(cursor.take(STORE_ID_LEN)?);
        let key_generation = cursor.u64()?;
        let commit_generation = cursor.u64()?;
        let nonce_counter = cursor.u64()?;
        let revision = MemoryRevision(cursor.u64()?);
        let tombstone_generation = cursor.u64()?;
        let tombstone_len = cursor.u32()?;
        let mut tombstone_digest = [0u8; DIGEST_LEN];
        tombstone_digest.copy_from_slice(cursor.take(DIGEST_LEN)?);
        let tombstone_high_water = cursor.u64()?;
        let tombstone_revocations = cursor.u32()?;
        let deletion_epoch = cursor.u64()?;
        let active = Slot::from_code(cursor.u8()?).ok_or(StoreError::Decode)?;
        if cursor.u8()? != 0 {
            return Err(StoreError::Decode);
        }
        let mut records = [SlotRecord::absent(Slot::A), SlotRecord::absent(Slot::B)];
        for index in 0..2 {
            let present = match cursor.u8()? {
                0 => false,
                1 => true,
                _ => return Err(StoreError::Decode),
            };
            let slot = Slot::from_code(cursor.u8()?).ok_or(StoreError::Decode)?;
            if cursor.u16()? != 0 {
                return Err(StoreError::Decode);
            }
            let revision = MemoryRevision(cursor.u64()?);
            let commit_generation = cursor.u64()?;
            let len = cursor.u32()?;
            let mut digest = [0u8; DIGEST_LEN];
            digest.copy_from_slice(cursor.take(DIGEST_LEN)?);
            if slot.index() != index {
                return Err(StoreError::Decode);
            }
            records[index] = SlotRecord {
                present,
                slot,
                revision,
                commit_generation,
                len,
                digest,
            };
        }
        if !cursor.is_empty() {
            return Err(StoreError::Decode);
        }
        if store_id.iter().all(|&byte| byte == 0) || key_generation == 0 || commit_generation == 0 {
            return Err(StoreError::Decode);
        }
        if tombstone_generation != commit_generation {
            return Err(StoreError::Decode);
        }
        if !records[active.index()].present {
            return Err(StoreError::Decode);
        }
        Ok(Self {
            store_id,
            key_generation,
            commit_generation,
            nonce_counter,
            revision,
            tombstone_generation,
            tombstone_len,
            tombstone_digest,
            tombstone_high_water,
            tombstone_revocations,
            deletion_epoch,
            active,
            records,
        })
    }
}

impl SlotRecord {
    const ENCODED_LEN: usize = 1 + 1 + 2 + 8 + 8 + 4 + DIGEST_LEN;
}

/// 删除高水位:墓碑里出现过的最大删除水位线与清空代次。
fn deletion_high_water(tombstones: &Tombstones) -> u64 {
    let mut high = tombstones.clear_epoch();
    for words in tombstones.deleted_words().values() {
        for &watermark in words.values() {
            high = high.max(watermark);
        }
    }
    for &watermark in tombstones.deleted_scopes().values() {
        high = high.max(watermark);
    }
    high
}

/// 越界读取即拒绝的游标。
struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], StoreError> {
        let end = self.position.checked_add(len).ok_or(StoreError::Decode)?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or(StoreError::Decode)?;
        self.position = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<(), StoreError> {
        self.take(len).map(|_| ())
    }

    fn u8(&mut self) -> Result<u8, StoreError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, StoreError> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().map_err(|_| StoreError::Decode)?,
        ))
    }

    fn u32(&mut self) -> Result<u32, StoreError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| StoreError::Decode)?,
        ))
    }

    fn u64(&mut self) -> Result<u64, StoreError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| StoreError::Decode)?,
        ))
    }

    const fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }
}

const _: () = assert!(SlotRecord::ENCODED_LEN == 56);

/// 跨平台对象身份:卷/设备标识 + 文件或目录 ID。
///
/// Windows 取 `FILE_ID_INFO` 的 128-bit FileId 与卷序列号;Unix 取
/// `dev`/`ino`。只用于同一次操作前后的对象是否仍是同一个,不进入 AAD。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ObjectIdentity {
    volume: u64,
    file_id: [u8; 16],
}

/// 同目录临时工件。Windows 上必须避开 `FILE_FLAG_DELETE_ON_CLOSE`:本模块
/// 要在关闭句柄后按平台原语显式替换,不能让临时文件在替换前被删除。
struct TempArtifact {
    path: PathBuf,
    file: Option<File>,
}

impl TempArtifact {
    fn create(dir: &Path) -> Result<Self, StoreError> {
        let (file, path) = sys::create_temp(dir)?;
        Ok(Self {
            path,
            file: Some(file),
        })
    }

    fn identity(&self) -> Result<ObjectIdentity, StoreError> {
        sys::file_identity(self.file.as_ref().ok_or(StoreError::Io)?)
    }

    fn write_and_sync(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        let file = self.file.as_mut().ok_or(StoreError::Io)?;
        file.write_all(bytes).map_err(|_| StoreError::Io)?;
        file.sync_all().map_err(|_| StoreError::Io)
    }

    fn close(&mut self) {
        self.file = None;
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.path = PathBuf::new();
    }
}

impl Drop for TempArtifact {
    fn drop(&mut self) {
        self.file = None;
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 用同目录独立临时文件写完、同步,再按平台语义原子替换,并做句柄级
/// 对象身份/父链稳定性核验与逐字节回读。
///
/// 传进来的是已经封装好的字节;临时文件里不会出现明文记忆。任何必需
/// 刷写/替换/身份核验失败都返回错误,绝不签发耐久 ACK。
fn write_atomically(
    path: &Path,
    bytes: &[u8],
    fail_directory_sync: bool,
) -> Result<DurabilityAckLevel, StoreError> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_before = sys::parent_chain_identity(dir)?;
    let mut temp = TempArtifact::create(dir)?;
    let temp_identity = temp.identity()?;
    temp.write_and_sync(bytes)?;
    // 替换前先回读临时文件:内容不一致时绝不覆盖旧工件。
    verify_on_disk(temp.path(), bytes)?;
    temp.close();
    sys::replace_file(temp.path(), path)?;
    temp.disarm();
    // Windows 上显式 FlushFileBuffers;Unix 再 sync 一次替换后的目标。
    sys::flush_file(path)?;
    sys::verify_replaced(path, temp_identity, dir)?;
    verify_on_disk(path, bytes)?;
    if fail_directory_sync {
        // 目录项未刷写:只能证明文件内容可见,不能签发任何 ACK。
        return Err(StoreError::Io);
    }
    let level = sys::sync_directory(dir)?;
    let parent_after = sys::parent_chain_identity(dir)?;
    if parent_after != parent_before {
        // 父链在提交过程中漂移:拒绝返回成功。
        return Err(StoreError::Io);
    }
    sys::verify_replaced(path, temp_identity, dir)?;
    verify_on_disk(path, bytes)?;
    Ok(level)
}

/// 删除一个受保护文件,并完成目录刷写与「确实不存在」回读。
fn remove_file_durably(path: &Path) -> Result<bool, StoreError> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_before = sys::parent_chain_identity(dir)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(StoreError::Decode),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(StoreError::Io),
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(StoreError::Io),
    }
    let level = sys::sync_directory(dir)?;
    let parent_after = sys::parent_chain_identity(dir)?;
    if parent_after != parent_before || !level.is_power_loss_verified() {
        return Err(StoreError::Io);
    }
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        _ => Err(StoreError::Io),
    }
}

/// 回读校验:写入并改名之后,磁盘上的内容必须与刚写的字节完全一致。
fn verify_on_disk(path: &Path, expected: &[u8]) -> Result<(), StoreError> {
    let file = File::open(path).map_err(|_| StoreError::Io)?;
    sys::verify_read_handle(path, &file)?;
    let mut buffer = Vec::with_capacity(expected.len());
    let read = file
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| StoreError::Io)?;
    if read != expected.len() || buffer != expected {
        return Err(StoreError::Io);
    }
    Ok(())
}

/// 有界读取:先看元数据长度,超限直接拒绝,绝不先无界分配再验头。
///
/// 只把**明确的 `NotFound`** 当缺失;权限拒绝/介质错误一律返回错误。
fn bounded_read(path: &Path, max: usize) -> Result<Option<Vec<u8>>, StoreError> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_before = sys::parent_chain_identity(dir)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StoreError::Io),
    };
    // 符号链接、重解析点替身、目录占位都不是合法的库文件。
    if !meta.file_type().is_file() {
        return Err(StoreError::Decode);
    }
    if meta.len() > max as u64 {
        return Err(StoreError::Decode);
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StoreError::Io),
    };
    // 打开后核对句柄最终对象,防止按名检查与读取之间被替换。
    sys::verify_read_handle(path, &file)?;
    let hint = usize::try_from(meta.len()).map_err(|_| StoreError::Decode)?;
    let mut buffer = Vec::with_capacity(hint);
    let read = file
        .take(max as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| StoreError::Io)?;
    if read > max {
        return Err(StoreError::Decode);
    }
    let parent_after = sys::parent_chain_identity(dir)?;
    if parent_after != parent_before {
        return Err(StoreError::Io);
    }
    Ok(Some(buffer))
}

/// 目录里是否已有任何**库证据**。
///
/// 只认清单、槽与墓碑:单独一份尚未配上任何提交的主密钥(首建中途崩溃)
/// 不含任何个人记忆,可以安全地重新配对,不必把新用户永久锁死。
/// 读取失败(权限/介质)一律按「有证据」处理:无法证明是空库时绝不当新库。
fn evidence_present(dir: &Path) -> Result<bool, StoreError> {
    for name in [
        METADATA_FILE,
        SNAPSHOT_A_FILE,
        SNAPSHOT_B_FILE,
        TOMBSTONES_FILE,
    ] {
        match fs::symlink_metadata(dir.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(StoreError::Io),
        }
    }
    Ok(false)
}

/// 跨会话排他写锁(整文件 OS 锁),句柄关闭即释放。
struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_write_lock(dir: &Path) -> Result<LockGuard, StoreError> {
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| StoreError::Io)?;
    // 锁文件也必须按打开句柄核对最终对象/所有者,防止按名替换。
    sys::verify_read_handle(&path, &file)?;
    match file.try_lock() {
        Ok(()) => Ok(LockGuard { file }),
        Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::Locked),
        Err(std::fs::TryLockError::Error(_)) => Err(StoreError::Io),
    }
}

pub(crate) fn random_store_id() -> Result<[u8; STORE_ID_LEN], StoreError> {
    let mut id = [0u8; STORE_ID_LEN];
    sys::random_bytes(&mut id)?;
    // 全零标识会让「未初始化」与真实标识混淆,直接拒绝。
    if id.iter().all(|&byte| byte == 0) {
        return Err(StoreError::Protection);
    }
    Ok(id)
}

/// 可靠擦除:`write_volatile` + 编译器栅栏,不接受被优化掉。
fn zeroize(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// 新建受保护文件的结果。
///
/// Windows 生产路径用它区分「创建成功」与「已存在(绝不覆盖)」;非 Windows
/// 只在测试里驱动 create-only 语义,因此允许在纯 Linux 构建中暂时未用。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CreateOutcome {
    Created,
    Exists,
}

/// 平台文件系统原语。
mod sys {
    #[cfg(not(windows))]
    pub(super) use portable_impl::*;
    #[cfg(windows)]
    pub(super) use windows_impl::*;

    #[cfg(windows)]
    mod windows_impl {
        use std::fs::File;
        use std::io::Write;
        use std::mem::size_of;
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        use std::path::Path;

        use windows::Win32::Foundation::{
            ERROR_FILE_EXISTS, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, GENERIC_READ,
            GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
        };
        use windows::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid,
            GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        };
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
            FILE_ID_INFO, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FILE_TYPE_DISK, FileIdInfo, FlushFileBuffers, GetFileAttributesW,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
            GetFinalPathNameByHandleW, GetFullPathNameW, INVALID_FILE_ATTRIBUTES, MOVE_FILE_FLAGS,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING,
            REPLACEFILE_WRITE_THROUGH, ReplaceFileW, VOLUME_NAME_DOS,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        use windows::core::PCWSTR;

        use crate::memory_store::{CreateOutcome, DurabilityAckLevel, ObjectIdentity, StoreError};

        /// `FILE_ALL_ACCESS`:受保护 DACL 里给用户与 SYSTEM 的完整权限。
        const FILE_ALL_ACCESS: u32 = 0x001f_01ff;
        /// `ACCESS_ALLOWED_ACE_TYPE`。
        const ACCESS_ALLOWED: u8 = 0;
        /// `OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`:目录 ACE 必须可继承。
        const INHERIT_CHILDREN: u8 = 0x01 | 0x02;
        /// Windows SID 长度上限(含将来扩展)。
        const MAX_SID_BYTES: usize = 68;
        /// `LOCAL_SYSTEM` 的字符串形式。
        const SYSTEM_SID: &str = "S-1-5-18";

        fn wide(path: &Path) -> Result<Vec<u16>, StoreError> {
            let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
            if units.is_empty() || units.contains(&0) {
                return Err(StoreError::Protection);
            }
            units.push(0);
            Ok(units)
        }

        /// 在目标目录创建同目录临时文件。
        ///
        /// 有意不使用 `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE`:
        /// 本模块需要在句柄关闭后显式 `ReplaceFileW`/`MoveFileExW`,临时
        /// 文件不能在此之前被自动删除。名字用系统 RNG,`CREATE_NEW` 防碰撞。
        pub(in crate::memory_store) fn create_temp(
            dir: &Path,
        ) -> Result<(File, std::path::PathBuf), StoreError> {
            use std::fmt::Write as _;
            for _ in 0..32 {
                let mut random = [0u8; 16];
                random_bytes(&mut random)?;
                let mut name = String::from(".lueying-");
                for byte in random {
                    let _ = write!(&mut name, "{byte:02x}");
                }
                let path = dir.join(name);
                let units = wide(&path)?;
                let handle = match unsafe {
                    CreateFileW(
                        PCWSTR(units.as_ptr()),
                        GENERIC_READ.0 | GENERIC_WRITE.0,
                        FILE_SHARE_MODE(
                            FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0,
                        ),
                        None,
                        CREATE_NEW,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    )
                } {
                    Ok(handle) => handle,
                    Err(error) => {
                        let code = (error.code().0 & 0xffff) as u32;
                        if code == ERROR_FILE_EXISTS.0 {
                            continue;
                        }
                        return Err(StoreError::Io);
                    }
                };
                let file = unsafe { File::from_raw_handle(handle.0 as _) };
                return Ok((file, path));
            }
            Err(StoreError::Io)
        }

        /// 当前进程实际用户 SID(及其字符串形式)。
        struct CurrentUser {
            sid: Vec<u64>,
            sid_string: String,
        }

        impl CurrentUser {
            fn psid(&self) -> PSID {
                PSID(self.sid.as_ptr().cast_mut().cast())
            }
        }

        fn current_user() -> Result<CurrentUser, StoreError> {
            let mut token = HANDLE::default();
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
                .map_err(|_| StoreError::Protection)?;
            let token = HandleGuard(token);

            let mut needed = 0u32;
            let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
            if needed == 0 || needed as usize > 4096 {
                return Err(StoreError::Protection);
            }
            // u64 缓冲保证 TOKEN_USER / SID 的对齐。
            let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
            unsafe {
                GetTokenInformation(
                    token.0,
                    TokenUser,
                    Some(buffer.as_mut_ptr().cast()),
                    needed,
                    &mut needed,
                )
            }
            .map_err(|_| StoreError::Protection)?;
            let sid = unsafe { (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid };
            if sid.0.is_null() {
                return Err(StoreError::Protection);
            }
            let sid_len = unsafe { GetLengthSid(sid) } as usize;
            if sid_len == 0 || sid_len > MAX_SID_BYTES {
                return Err(StoreError::Protection);
            }
            let mut copy = vec![0u64; sid_len.div_ceil(size_of::<u64>())];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    sid.0 as *const u8,
                    copy.as_mut_ptr().cast::<u8>(),
                    sid_len,
                )
            };
            let sid_string = sid_to_string(sid)?;
            Ok(CurrentUser {
                sid: copy,
                sid_string,
            })
        }

        fn sid_to_string(sid: PSID) -> Result<String, StoreError> {
            let mut out = windows::core::PWSTR::null();
            unsafe { ConvertSidToStringSidW(sid, &mut out) }.map_err(|_| StoreError::Protection)?;
            let text = unsafe { out.to_string() }.map_err(|_| StoreError::Protection);
            unsafe {
                let _ = LocalFree(Some(HLOCAL(out.0.cast())));
            }
            text
        }

        /// 用 SDDL 构造受保护安全描述符(`D:P` 真正阻断继承)。
        fn security_descriptor(sddl: &str) -> Result<OwnedDescriptor, StoreError> {
            let units: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(units.as_ptr()),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )
            }
            .map_err(|_| StoreError::Protection)?;
            Ok(OwnedDescriptor(descriptor))
        }

        struct OwnedDescriptor(PSECURITY_DESCRIPTOR);

        impl Drop for OwnedDescriptor {
            fn drop(&mut self) {
                if !self.0.0.is_null() {
                    unsafe {
                        let _ = LocalFree(Some(HLOCAL(self.0.0)));
                    }
                }
            }
        }

        struct HandleGuard(HANDLE);

        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(self.0);
                }
            }
        }

        fn directory_sddl(user: &CurrentUser) -> String {
            format!(
                "O:{sid}G:SYD:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)",
                sid = user.sid_string
            )
        }

        fn file_sddl(user: &CurrentUser) -> String {
            format!(
                "O:{sid}G:SYD:P(A;;FA;;;{sid})(A;;FA;;;SY)",
                sid = user.sid_string
            )
        }

        fn security_attributes(descriptor: &OwnedDescriptor) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0.0,
                bInheritHandle: windows::core::BOOL(0),
            }
        }

        /// 创建或确认「仅当前用户 + SYSTEM」的受保护目录。
        pub(in crate::memory_store) fn ensure_dir(path: &Path) -> Result<(), StoreError> {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|_| StoreError::Io)?;
            }
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(path);
            let chain_before = parent_chain_identity(parent)?;
            let user = current_user()?;
            let descriptor = security_descriptor(&directory_sddl(&user))?;
            let attributes = security_attributes(&descriptor);
            let units = wide(path)?;
            let created = unsafe { CreateDirectoryW(PCWSTR(units.as_ptr()), Some(&attributes)) };
            if created.is_err() {
                let meta = std::fs::symlink_metadata(path).map_err(|_| StoreError::Io)?;
                if !meta.is_dir() {
                    return Err(StoreError::Protection);
                }
                verify_not_reparse(&units)?;
            }
            // 已存在(或刚创建)都重新落一遍受保护 DACL,并核验有效 ACL。
            apply_protected_dacl(path, &user, &descriptor)?;
            verify_protected(path, &user, true)?;
            // 路径检查之后再按打开的句柄核对最终对象、所有者与父链。
            let handle = open_handle(path, true, false)?;
            verify_object_handle(handle.0, path, None, Some(&user), true, true)?;
            let chain_after = parent_chain_identity(parent)?;
            if chain_after != chain_before {
                return Err(StoreError::Protection);
            }
            Ok(())
        }

        /// create-only 原子创建受保护文件:目标已存在时绝不覆盖。
        pub(in crate::memory_store) fn create_new_file(
            path: &Path,
            bytes: &[u8],
        ) -> Result<CreateOutcome, StoreError> {
            let user = current_user()?;
            let descriptor = security_descriptor(&file_sddl(&user))?;
            let attributes = security_attributes(&descriptor);
            let units = wide(path)?;
            let handle = match unsafe {
                CreateFileW(
                    PCWSTR(units.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_MODE(0),
                    Some(&attributes),
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(handle) => handle,
                Err(error) => {
                    let code = (error.code().0 & 0xffff) as u32;
                    if code == ERROR_FILE_EXISTS.0 || code == 183 {
                        return Ok(CreateOutcome::Exists);
                    }
                    return Err(StoreError::Io);
                }
            };
            let written = (|| {
                let mut file = unsafe { File::from_raw_handle(handle.0 as _) };
                file.write_all(bytes).map_err(|_| StoreError::Io)?;
                file.sync_all().map_err(|_| StoreError::Io)?;
                // 句柄仍然打开时核对最终对象/所有者,避免按名复核的 TOCTOU。
                verify_object_handle(
                    HANDLE(file.as_raw_handle() as _),
                    path,
                    None,
                    Some(&user),
                    false,
                    true,
                )
            })();
            if let Err(error) = written {
                // 半成品绝不能留下:删除后让下一次启动重新建钥。
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
            if let Err(error) = verify_protected(path, &user, false) {
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
            Ok(CreateOutcome::Created)
        }

        /// 用不受限 RNG(系统首选)填充随机字节。
        pub(in crate::memory_store) fn random_bytes(dst: &mut [u8]) -> Result<(), StoreError> {
            unsafe {
                windows::Win32::Security::Cryptography::BCryptGenRandom(
                    None,
                    dst,
                    windows::Win32::Security::Cryptography::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            }
            .ok()
            .map_err(|_| StoreError::Protection)
        }

        /// 打开目标并立即用句柄核验,避免「先按名检查、再按名使用」。
        fn open_handle(
            path: &Path,
            directory: bool,
            write: bool,
        ) -> Result<HandleGuard, StoreError> {
            let units = wide(path)?;
            let mut flags = FILE_FLAG_OPEN_REPARSE_POINT.0;
            if directory {
                flags |= FILE_FLAG_BACKUP_SEMANTICS.0;
            }
            let mut access = GENERIC_READ.0;
            if write {
                access |= GENERIC_WRITE.0;
            }
            let share =
                FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0);
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(units.as_ptr()),
                    access,
                    share,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(flags),
                    None,
                )
            }
            .map_err(|_| StoreError::Io)?;
            Ok(HandleGuard(handle))
        }

        fn object_identity_from_handle(handle: HANDLE) -> Result<ObjectIdentity, StoreError> {
            let mut info = FILE_ID_INFO::default();
            unsafe {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    (&mut info as *mut FILE_ID_INFO).cast(),
                    size_of::<FILE_ID_INFO>() as u32,
                )
            }
            .map_err(|_| StoreError::Protection)?;
            Ok(ObjectIdentity {
                volume: info.VolumeSerialNumber,
                file_id: info.FileId.Identifier,
            })
        }

        /// 文件句柄身份(临时文件落盘前取,替换后再比对)。
        pub(in crate::memory_store) fn file_identity(
            file: &File,
        ) -> Result<ObjectIdentity, StoreError> {
            let handle = HANDLE(file.as_raw_handle() as _);
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(handle, &mut info) }
                .map_err(|_| StoreError::Protection)?;
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
            {
                return Err(StoreError::Protection);
            }
            if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
                return Err(StoreError::Protection);
            }
            object_identity_from_handle(handle)
        }

        fn final_path(handle: HANDLE) -> Result<Vec<u16>, StoreError> {
            let mut buffer = vec![0u16; 512];
            loop {
                let len =
                    unsafe { GetFinalPathNameByHandleW(handle, &mut buffer, VOLUME_NAME_DOS) };
                if len == 0 {
                    return Err(StoreError::Protection);
                }
                if (len as usize) < buffer.len() {
                    buffer.truncate(len as usize);
                    return Ok(strip_verbatim_prefix(buffer));
                }
                buffer.resize(len as usize + 1, 0);
            }
        }

        fn full_path(path: &Path) -> Result<Vec<u16>, StoreError> {
            let units = wide(path)?;
            let mut buffer = vec![0u16; 512];
            loop {
                let len =
                    unsafe { GetFullPathNameW(PCWSTR(units.as_ptr()), Some(&mut buffer), None) };
                if len == 0 {
                    return Err(StoreError::Protection);
                }
                if (len as usize) < buffer.len() {
                    buffer.truncate(len as usize);
                    return Ok(strip_verbatim_prefix(buffer));
                }
                buffer.resize(len as usize + 1, 0);
            }
        }

        /// `\\?\` / `\\?\UNC\` 前缀归一化;全程 UTF-16,不做有损转换。
        fn strip_verbatim_prefix(mut path: Vec<u16>) -> Vec<u16> {
            let verbatim = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
            if path.starts_with(&verbatim) {
                path.drain(..4);
                let unc = [b'U' as u16, b'N' as u16, b'C' as u16, b'\\' as u16];
                if path.starts_with(&unc) {
                    let rest = path[4..].to_vec();
                    path = vec![b'\\' as u16, b'\\' as u16];
                    path.extend_from_slice(&rest);
                }
            }
            path
        }

        fn path_eq(left: &[u16], right: &[u16]) -> bool {
            left.len() == right.len()
                && left.iter().zip(right).all(|(&left, &right)| {
                    left == right
                        || (left < 0x80
                            && right < 0x80
                            && (left as u8).eq_ignore_ascii_case(&(right as u8)))
                })
        }

        /// 句柄级最终对象核验:最终路径、所有者 SID、卷序列号 + 128-bit
        /// 文件 ID、是否重解析点/目录、以及可选的受保护 DACL。
        fn verify_object_handle(
            handle: HANDLE,
            path: &Path,
            expected: Option<ObjectIdentity>,
            user: Option<&CurrentUser>,
            directory: bool,
            require_protected_acl: bool,
        ) -> Result<(), StoreError> {
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(handle, &mut info) }
                .map_err(|_| StoreError::Protection)?;
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return Err(StoreError::Protection);
            }
            let is_directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            if is_directory != directory {
                return Err(StoreError::Protection);
            }
            if !directory && unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
                return Err(StoreError::Protection);
            }
            let identity = object_identity_from_handle(handle)?;
            if let Some(expected) = expected
                && expected != identity
            {
                return Err(StoreError::Protection);
            }
            let actual_path = final_path(handle)?;
            let expected_path = full_path(path)?;
            if !path_eq(&actual_path, &expected_path) {
                return Err(StoreError::Protection);
            }
            if let Some(user) = user {
                let mut owner = PSID::default();
                let mut dacl: *mut ACL = std::ptr::null_mut();
                let mut descriptor = PSECURITY_DESCRIPTOR::default();
                let security_info = if require_protected_acl {
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION
                } else {
                    OWNER_SECURITY_INFORMATION
                };
                let status = unsafe {
                    GetSecurityInfo(
                        handle,
                        SE_FILE_OBJECT,
                        security_info,
                        Some(&mut owner),
                        None,
                        if require_protected_acl {
                            Some(&mut dacl)
                        } else {
                            None
                        },
                        None,
                        Some(&mut descriptor),
                    )
                };
                if status.is_err() || descriptor.0.is_null() || owner.0.is_null() {
                    return Err(StoreError::Protection);
                }
                let descriptor = NamedDescriptor(descriptor);
                unsafe { windows::Win32::Security::EqualSid(owner, user.psid()) }
                    .map_err(|_| StoreError::Protection)?;
                if require_protected_acl {
                    if dacl.is_null() {
                        return Err(StoreError::Protection);
                    }
                    verify_descriptor(descriptor.0, dacl, user, directory)?;
                }
            }
            Ok(())
        }

        fn verify_descriptor(
            descriptor: PSECURITY_DESCRIPTOR,
            dacl: *mut ACL,
            user: &CurrentUser,
            directory: bool,
        ) -> Result<(), StoreError> {
            let mut control = 0u16;
            let mut revision = 0u32;
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
                .map_err(|_| StoreError::Protection)?;
            if control & SE_DACL_PROTECTED.0 == 0 {
                return Err(StoreError::Protection);
            }
            let mut size = ACL_SIZE_INFORMATION::default();
            unsafe {
                GetAclInformation(
                    dacl,
                    (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            }
            .map_err(|_| StoreError::Protection)?;
            if size.AceCount != 2 {
                return Err(StoreError::Protection);
            }
            let mut saw_user = false;
            let mut saw_system = false;
            for index in 0..size.AceCount {
                let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
                unsafe { GetAce(dacl, index, &mut ace) }.map_err(|_| StoreError::Protection)?;
                if ace.is_null() {
                    return Err(StoreError::Protection);
                }
                let ace = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
                if ace.Header.AceType != ACCESS_ALLOWED
                    || ace.Mask & FILE_ALL_ACCESS != FILE_ALL_ACCESS
                {
                    return Err(StoreError::Protection);
                }
                let inheritable = ace.Header.AceFlags & INHERIT_CHILDREN == INHERIT_CHILDREN;
                if inheritable != directory {
                    return Err(StoreError::Protection);
                }
                let sid = PSID((&ace.SidStart as *const u32).cast_mut().cast());
                let text = sid_to_string(sid)?;
                if text == user.sid_string {
                    saw_user = true;
                } else if text == SYSTEM_SID {
                    saw_system = true;
                } else {
                    return Err(StoreError::Protection);
                }
            }
            if !saw_user || !saw_system {
                return Err(StoreError::Protection);
            }
            Ok(())
        }

        /// 父链(含起点目录)的对象身份快照;任一祖先被替换/重解析即不同。
        pub(in crate::memory_store) fn parent_chain_identity(
            path: &Path,
        ) -> Result<Vec<ObjectIdentity>, StoreError> {
            let mut chain = Vec::new();
            let mut current = Some(path);
            while let Some(dir) = current {
                if dir.as_os_str().is_empty() {
                    break;
                }
                let handle = open_handle(dir, true, false)?;
                verify_object_handle(handle.0, dir, None, None, true, false)?;
                chain.push(object_identity_from_handle(handle.0)?);
                current = dir.parent();
            }
            Ok(chain)
        }

        /// 按平台语义原子替换:目标存在用 `ReplaceFileW`,不存在用
        /// `MoveFileExW`;两者都带 write-through 标志,错误绝不吞掉。
        pub(in crate::memory_store) fn replace_file(
            temp: &Path,
            target: &Path,
        ) -> Result<(), StoreError> {
            let temp_units = wide(temp)?;
            let target_units = wide(target)?;
            let attributes = unsafe { GetFileAttributesW(PCWSTR(target_units.as_ptr())) };
            if attributes == INVALID_FILE_ATTRIBUTES {
                let flags = MOVE_FILE_FLAGS(MOVEFILE_REPLACE_EXISTING.0 | MOVEFILE_WRITE_THROUGH.0);
                unsafe {
                    MoveFileExW(
                        PCWSTR(temp_units.as_ptr()),
                        PCWSTR(target_units.as_ptr()),
                        flags,
                    )
                }
                .map_err(|_| StoreError::Io)?;
            } else {
                if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    return Err(StoreError::Protection);
                }
                unsafe {
                    ReplaceFileW(
                        PCWSTR(target_units.as_ptr()),
                        PCWSTR(temp_units.as_ptr()),
                        PCWSTR::null(),
                        REPLACEFILE_WRITE_THROUGH,
                        None,
                        None,
                    )
                }
                .map_err(|_| StoreError::Io)?;
            }
            Ok(())
        }

        /// 替换后显式刷写目标文件句柄。
        pub(in crate::memory_store) fn flush_file(path: &Path) -> Result<(), StoreError> {
            let handle = open_handle(path, false, true)?;
            unsafe { FlushFileBuffers(handle.0) }.map_err(|_| StoreError::Io)
        }

        /// 替换后核验:目标仍是临时文件那个对象,最终路径/所有者正确。
        pub(in crate::memory_store) fn verify_replaced(
            path: &Path,
            expected: ObjectIdentity,
            _parent: &Path,
        ) -> Result<(), StoreError> {
            let user = current_user()?;
            let handle = open_handle(path, false, false)?;
            verify_object_handle(handle.0, path, Some(expected), Some(&user), false, false)
        }

        /// 读取时核对打开句柄的最终对象、所有者与非重解析。
        pub(in crate::memory_store) fn verify_read_handle(
            path: &Path,
            file: &File,
        ) -> Result<(), StoreError> {
            let user = current_user()?;
            verify_object_handle(
                HANDLE(file.as_raw_handle() as _),
                path,
                None,
                Some(&user),
                false,
                false,
            )
        }

        /// 目录项刷写。成功才可签发 `PowerLossVerified`;只有卷明确不支持
        /// 目录 Flush 时才降为 `ProcessCrashSafe`,其它错误一律失败。
        pub(in crate::memory_store) fn sync_directory(
            dir: &Path,
        ) -> Result<DurabilityAckLevel, StoreError> {
            let handle = open_handle(dir, true, true)?;
            match unsafe { FlushFileBuffers(handle.0) } {
                Ok(()) => Ok(DurabilityAckLevel::PowerLossVerified),
                Err(error) => {
                    let code = (error.code().0 & 0xffff) as u32;
                    if code == ERROR_INVALID_FUNCTION.0 || code == ERROR_NOT_SUPPORTED.0 {
                        Ok(DurabilityAckLevel::ProcessCrashSafe)
                    } else {
                        Err(StoreError::Io)
                    }
                }
            }
        }

        fn verify_not_reparse(units: &[u16]) -> Result<(), StoreError> {
            let attributes = unsafe { GetFileAttributesW(PCWSTR(units.as_ptr())) };
            if attributes == INVALID_FILE_ATTRIBUTES
                || attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            {
                return Err(StoreError::Protection);
            }
            Ok(())
        }

        fn apply_protected_dacl(
            path: &Path,
            user: &CurrentUser,
            descriptor: &OwnedDescriptor,
        ) -> Result<(), StoreError> {
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut present = windows::core::BOOL(0);
            let mut defaulted = windows::core::BOOL(0);
            unsafe {
                GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
            }
            .map_err(|_| StoreError::Protection)?;
            if !present.as_bool() || dacl.is_null() || defaulted.as_bool() {
                return Err(StoreError::Protection);
            }
            let units = wide(path)?;
            let status = unsafe {
                windows::Win32::Security::Authorization::SetNamedSecurityInfoW(
                    PCWSTR(units.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION
                        | PROTECTED_DACL_SECURITY_INFORMATION
                        | OWNER_SECURITY_INFORMATION,
                    Some(user.psid()),
                    None,
                    Some(dacl),
                    None,
                )
            };
            if status.is_err() {
                return Err(StoreError::Protection);
            }
            Ok(())
        }

        /// 句柄级核验:所有者必须是当前用户、DACL 必须阻断继承、且只有
        /// 用户与 SYSTEM 两个允许 ACE。
        fn verify_protected(
            path: &Path,
            user: &CurrentUser,
            directory: bool,
        ) -> Result<(), StoreError> {
            let units = wide(path)?;
            verify_not_reparse(&units)?;
            let mut owner = PSID::default();
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            let status = unsafe {
                GetNamedSecurityInfoW(
                    PCWSTR(units.as_ptr()),
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    Some(&mut owner),
                    None,
                    Some(&mut dacl),
                    None,
                    &mut descriptor,
                )
            };
            if status.is_err() || descriptor.0.is_null() || owner.0.is_null() || dacl.is_null() {
                return Err(StoreError::Protection);
            }
            let descriptor = NamedDescriptor(descriptor);
            unsafe { windows::Win32::Security::EqualSid(owner, user.psid()) }
                .map_err(|_| StoreError::Protection)?;
            // 目录 ACE 必须可继承给子对象;文件 ACE 不得再往下继承。
            verify_descriptor(descriptor.0, dacl, user, directory)
        }

        struct NamedDescriptor(PSECURITY_DESCRIPTOR);

        impl Drop for NamedDescriptor {
            fn drop(&mut self) {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.0)));
                }
            }
        }

        /// 回归测试用:逐条读出 DACL 里允许 ACE 的 `AceFlags` 与 SID 文本。
        ///
        /// 只用于在真机上钉住 `INHERIT_CHILDREN` 的语义(SPEC §8.1 Bug 3),
        /// 生产代码不调用。
        #[cfg(test)]
        pub(in crate::memory_store) fn ace_summary(
            path: &Path,
        ) -> Result<Vec<(u8, String)>, StoreError> {
            let units = wide(path)?;
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            let status = unsafe {
                GetNamedSecurityInfoW(
                    PCWSTR(units.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(&mut dacl),
                    None,
                    &mut descriptor,
                )
            };
            if status.is_err() || descriptor.0.is_null() || dacl.is_null() {
                return Err(StoreError::Protection);
            }
            let _guard = NamedDescriptor(descriptor);
            let mut size = ACL_SIZE_INFORMATION::default();
            unsafe {
                GetAclInformation(
                    dacl,
                    (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            }
            .map_err(|_| StoreError::Protection)?;
            let mut entries = Vec::new();
            for index in 0..size.AceCount {
                let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
                unsafe { GetAce(dacl, index, &mut ace) }.map_err(|_| StoreError::Protection)?;
                if ace.is_null() {
                    return Err(StoreError::Protection);
                }
                let ace = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
                if ace.Header.AceType != ACCESS_ALLOWED {
                    return Err(StoreError::Protection);
                }
                let sid = PSID((&ace.SidStart as *const u32).cast_mut().cast());
                entries.push((ace.Header.AceFlags, sid_to_string(sid)?));
            }
            Ok(entries)
        }
    }

    #[cfg(not(windows))]
    mod portable_impl {
        use std::fs::{File, OpenOptions};
        use std::io::{Read, Write};
        use std::path::Path;

        use crate::memory_store::{CreateOutcome, DurabilityAckLevel, ObjectIdentity, StoreError};

        fn identity_from_metadata(meta: &std::fs::Metadata) -> Result<ObjectIdentity, StoreError> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Ok(ObjectIdentity {
                    volume: meta.dev(),
                    file_id: (meta.ino() as u128).to_le_bytes(),
                })
            }
            #[cfg(not(unix))]
            {
                let _ = meta;
                Err(StoreError::Protection)
            }
        }

        pub(in crate::memory_store) fn ensure_dir(path: &Path) -> Result<(), StoreError> {
            std::fs::create_dir_all(path).map_err(|_| StoreError::Io)?;
            let meta = std::fs::symlink_metadata(path).map_err(|_| StoreError::Io)?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(StoreError::Protection);
            }
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(path);
            parent_chain_identity(parent).map(|_| ())
        }

        pub(in crate::memory_store) fn create_temp(
            dir: &Path,
        ) -> Result<(File, std::path::PathBuf), StoreError> {
            for _ in 0..32 {
                let mut random = [0u8; 16];
                random_bytes(&mut random)?;
                let mut name = String::from(".lueying-");
                for byte in random {
                    use std::fmt::Write as _;
                    let _ = write!(&mut name, "{byte:02x}");
                }
                let path = dir.join(name);
                let mut options = OpenOptions::new();
                options.read(true).write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                match options.open(&path) {
                    Ok(file) => return Ok((file, path)),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return Err(StoreError::Io),
                }
            }
            Err(StoreError::Io)
        }

        #[allow(dead_code)]
        pub(in crate::memory_store) fn create_new_file(
            path: &Path,
            bytes: &[u8],
        ) -> Result<CreateOutcome, StoreError> {
            let mut file = match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(CreateOutcome::Exists);
                }
                Err(_) => return Err(StoreError::Io),
            };
            file.write_all(bytes).map_err(|_| StoreError::Io)?;
            file.sync_all().map_err(|_| StoreError::Io)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|_| StoreError::Io)?;
            }
            Ok(CreateOutcome::Created)
        }

        pub(in crate::memory_store) fn file_identity(
            file: &File,
        ) -> Result<ObjectIdentity, StoreError> {
            let meta = file.metadata().map_err(|_| StoreError::Io)?;
            if !meta.is_file() {
                return Err(StoreError::Protection);
            }
            identity_from_metadata(&meta)
        }

        /// 父链(含起点目录)的对象身份快照。任何祖先被替换或变成符号
        /// 链接都会让快照不同。
        pub(in crate::memory_store) fn parent_chain_identity(
            path: &Path,
        ) -> Result<Vec<ObjectIdentity>, StoreError> {
            let mut chain = Vec::new();
            let mut current = Some(path);
            while let Some(dir) = current {
                if dir.as_os_str().is_empty() {
                    break;
                }
                let meta = std::fs::symlink_metadata(dir).map_err(|_| StoreError::Io)?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(StoreError::Protection);
                }
                chain.push(identity_from_metadata(&meta)?);
                current = dir.parent();
            }
            Ok(chain)
        }

        pub(in crate::memory_store) fn replace_file(
            temp: &Path,
            target: &Path,
        ) -> Result<(), StoreError> {
            std::fs::rename(temp, target).map_err(|_| StoreError::Io)
        }

        pub(in crate::memory_store) fn flush_file(path: &Path) -> Result<(), StoreError> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|_| StoreError::Io)?;
            file.sync_all().map_err(|_| StoreError::Io)
        }

        pub(in crate::memory_store) fn verify_replaced(
            path: &Path,
            expected: ObjectIdentity,
            _parent: &Path,
        ) -> Result<(), StoreError> {
            let meta = std::fs::symlink_metadata(path).map_err(|_| StoreError::Io)?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(StoreError::Protection);
            }
            if identity_from_metadata(&meta)? != expected {
                return Err(StoreError::Protection);
            }
            Ok(())
        }

        pub(in crate::memory_store) fn verify_read_handle(
            path: &Path,
            file: &File,
        ) -> Result<(), StoreError> {
            let by_name = std::fs::symlink_metadata(path).map_err(|_| StoreError::Io)?;
            if !by_name.is_file() || by_name.file_type().is_symlink() {
                return Err(StoreError::Protection);
            }
            let by_handle = file.metadata().map_err(|_| StoreError::Io)?;
            if identity_from_metadata(&by_name)? != identity_from_metadata(&by_handle)? {
                return Err(StoreError::Protection);
            }
            Ok(())
        }

        /// Unix 必须严格同步目录;失败绝不忽略,也绝不签发耐久 ACK。
        pub(in crate::memory_store) fn sync_directory(
            dir: &Path,
        ) -> Result<DurabilityAckLevel, StoreError> {
            let file = File::open(dir).map_err(|_| StoreError::Io)?;
            file.sync_all().map_err(|_| StoreError::Io)?;
            Ok(DurabilityAckLevel::PowerLossVerified)
        }

        pub(in crate::memory_store) fn random_bytes(dst: &mut [u8]) -> Result<(), StoreError> {
            #[cfg(unix)]
            {
                let mut file = File::open("/dev/urandom").map_err(|_| StoreError::Protection)?;
                file.read_exact(dst).map_err(|_| StoreError::Protection)?;
                return Ok(());
            }
            #[cfg(not(unix))]
            {
                // 非 Windows 非 Unix 只用于本地验证:用时钟与地址混合,明确
                // 不构成密码学随机源。
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                std::time::SystemTime::now().hash(&mut hasher);
                std::process::id().hash(&mut hasher);
                dst.as_ptr().hash(&mut hasher);
                let mut state = hasher.finish() | 1;
                for byte in dst.iter_mut() {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = state as u8;
                }
                Ok(())
            }
        }
    }
}

/// SHA-256(一次性摘要)。只用于把密文钉进认证提交清单,不用于口令派生。
mod sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    pub(super) fn digest(data: &[u8]) -> [u8; 32] {
        let mut state: [u32; 8] = [
            0x6a09_e667,
            0xbb67_ae85,
            0x3c6e_f372,
            0xa54f_f53a,
            0x510e_527f,
            0x9b05_688c,
            0x1f83_d9ab,
            0x5be0_cd19,
        ];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut padded = Vec::with_capacity(data.len() + 72);
        padded.extend_from_slice(data);
        padded.push(0x80);
        while padded.len() % 64 != 56 {
            padded.push(0);
        }
        padded.extend_from_slice(&bit_len.to_be_bytes());

        for chunk in padded.chunks_exact(64) {
            let mut w = [0u32; 64];
            for (index, word) in chunk.chunks_exact(4).enumerate() {
                w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
            }
            for index in 16..64 {
                let s0 = w[index - 15].rotate_right(7)
                    ^ w[index - 15].rotate_right(18)
                    ^ (w[index - 15] >> 3);
                let s1 = w[index - 2].rotate_right(17)
                    ^ w[index - 2].rotate_right(19)
                    ^ (w[index - 2] >> 10);
                w[index] = w[index - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[index - 7])
                    .wrapping_add(s1);
            }
            let mut a = state;
            for index in 0..64 {
                let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
                let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
                let temp1 = a[7]
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[index])
                    .wrapping_add(w[index]);
                let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
                let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
                let temp2 = s0.wrapping_add(maj);
                a[7] = a[6];
                a[6] = a[5];
                a[5] = a[4];
                a[4] = a[3].wrapping_add(temp1);
                a[3] = a[2];
                a[2] = a[1];
                a[1] = a[0];
                a[0] = temp1.wrapping_add(temp2);
            }
            for index in 0..8 {
                state[index] = state[index].wrapping_add(a[index]);
            }
        }

        let mut out = [0u8; 32];
        for (index, word) in state.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// DPAPI 保护器的密钥状态机。
#[cfg(windows)]
enum DpapiKeySlot {
    Unloaded,
    Ready(dpapi::MasterKey, KeyBinding),
    Missing,
    Failed(StoreError),
}

/// 测试替身:确定性认证加密,**不提供密码学强度**。
///
/// 只用来在 Linux 上验证信封/篡改拒绝/作用域绑定/绑定上下文/零明文落盘等
/// 行为;Windows 生产路径使用 CNG AES-256-GCM。
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use super::{
        AeadCipher, ENVELOPE_NONCE_LEN, ENVELOPE_TAG_LEN, EnvelopeProtector, PayloadProtector,
        ProtectionScope, StoreError,
    };

    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn mix(seed: u64, bytes: &[u8]) -> u64 {
        bytes.iter().fold(seed, |state, &byte| {
            (state ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
        })
    }

    /// 固定密钥的确定性测试原语;测试序号只用于避免同明文同密文,
    /// 不提供任何密码学随机性,也不是生产 nonce 方案。
    pub(crate) struct TestAead {
        key: [u8; 32],
        counter: AtomicU64,
    }

    impl TestAead {
        pub(crate) fn new(key: [u8; 32]) -> Self {
            Self {
                key,
                counter: AtomicU64::new(0),
            }
        }

        fn stream(&self, nonce: &[u8], len: usize) -> Vec<u8> {
            let seed = mix(FNV_OFFSET, &self.key) ^ mix(FNV_OFFSET, nonce);
            let mut out = Vec::with_capacity(len);
            let mut block = 0u64;
            while out.len() < len {
                let word = mix(seed, &block.to_le_bytes()).to_le_bytes();
                let take = (len - out.len()).min(word.len());
                out.extend_from_slice(&word[..take]);
                block = block.wrapping_add(1);
            }
            out
        }

        fn tag(&self, nonce: &[u8], aad: &[u8], ciphertext: &[u8]) -> [u8; ENVELOPE_TAG_LEN] {
            let seed = mix(FNV_OFFSET, &self.key) ^ mix(FNV_OFFSET, nonce);
            let first = mix(seed, aad);
            let second = mix(first, ciphertext);
            let mut tag = [0u8; ENVELOPE_TAG_LEN];
            tag[..8].copy_from_slice(&first.to_le_bytes());
            tag[8..].copy_from_slice(&second.to_le_bytes());
            tag
        }
    }

    impl AeadCipher for TestAead {
        fn random_nonce(&self, nonce: &mut [u8]) -> Result<(), StoreError> {
            if nonce.len() != ENVELOPE_NONCE_LEN {
                return Err(StoreError::Protection);
            }
            let counter = self.counter.fetch_add(1, Ordering::Relaxed).to_le_bytes();
            nonce[..8].copy_from_slice(&counter);
            nonce[8..].copy_from_slice(&self.key[..4]);
            Ok(())
        }

        fn seal(
            &self,
            nonce: &[u8],
            aad: &[u8],
            plaintext: &[u8],
        ) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
            let key_stream = self.stream(nonce, plaintext.len());
            let ciphertext: Vec<u8> = plaintext
                .iter()
                .zip(key_stream)
                .map(|(byte, key)| byte ^ key)
                .collect();
            let tag = self.tag(nonce, aad, &ciphertext);
            Ok((ciphertext, tag.to_vec()))
        }

        fn open(
            &self,
            nonce: &[u8],
            aad: &[u8],
            ciphertext: &[u8],
            tag: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            if tag.len() != ENVELOPE_TAG_LEN {
                return Err(StoreError::Protection);
            }
            let expected = self.tag(nonce, aad, ciphertext);
            let mut diff = 0u8;
            for (a, b) in expected.iter().zip(tag) {
                diff |= a ^ b;
            }
            if diff != 0 {
                return Err(StoreError::Protection);
            }
            let key_stream = self.stream(nonce, ciphertext.len());
            Ok(ciphertext
                .iter()
                .zip(key_stream)
                .map(|(byte, key)| byte ^ key)
                .collect())
        }
    }

    /// 用固定测试密钥构造认证信封。
    pub(crate) fn envelope(key: u8) -> EnvelopeProtector<TestAead> {
        EnvelopeProtector::new(TestAead::new([key; 32]))
    }

    /// 可在线切换为「保护失败」的保护器;用于故障注入。
    pub(crate) struct ToggleProtector {
        inner: EnvelopeProtector<TestAead>,
        fail: Arc<AtomicBool>,
    }

    impl ToggleProtector {
        pub(crate) fn new(fail: Arc<AtomicBool>) -> Self {
            Self {
                inner: envelope(0x33),
                fail,
            }
        }
    }

    impl PayloadProtector for ToggleProtector {
        fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.seal_scoped(ProtectionScope::Snapshot, payload)
        }

        fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.open_scoped(ProtectionScope::Snapshot, payload)
        }

        fn seal_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(StoreError::Protection);
            }
            self.inner.seal_scoped(scope, payload)
        }

        fn open_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(StoreError::Protection);
            }
            self.inner.open_scoped(scope, payload)
        }

        fn seal_bound(
            &self,
            ctx: &super::EnvelopeContext,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(StoreError::Protection);
            }
            self.inner.seal_bound(ctx, payload)
        }

        fn open_bound(
            &self,
            expected: &super::EnvelopeExpectation,
            payload: &[u8],
        ) -> Result<super::BoundPlaintext, StoreError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(StoreError::Protection);
            }
            self.inner.open_bound(expected, payload)
        }

        fn preflight(&self) -> Result<(), StoreError> {
            if self.fail.load(Ordering::Acquire) {
                Err(StoreError::Protection)
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{ToggleProtector, envelope};
    use super::*;
    use lueying_memory::consolidate::{
        Consolidator, ControlCommand, MAX_STABLE_QUEUE, MemoryFact, StableEvent,
    };
    use lueying_memory::event::CommitId;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    const NOW: u64 = 1_900_000_000;
    const SENTINEL: &str = "SYNTH_PRIVACY_SENTINEL_9F3A";

    fn commit(counter: u64) -> CommitId {
        CommitId {
            instance: 0x5eed,
            counter,
        }
    }

    fn word_event(counter: u64, word: &str) -> StableEvent {
        StableEvent::new(
            commit(counter),
            9,
            lueying_memory::event::MemoryScope::Global,
            NOW + counter,
            vec![MemoryFact::Word {
                key: "ni".to_owned(),
                word: word.to_owned(),
            }],
        )
    }

    fn store_in(dir: &tempfile::TempDir) -> MemoryStore {
        MemoryStore::new(dir.path().join("memory"))
    }

    fn sealed_store(dir: &tempfile::TempDir, key: u8) -> MemoryStore {
        MemoryStore::with_protector(dir.path().join("memory"), Box::new(envelope(key)))
    }

    fn state_with_word(word: &str) -> (Consolidator, ConsolidatorState) {
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, word));
        consolidator.step(MAX_STABLE_QUEUE);
        let state = consolidator.export_state();
        (consolidator, state)
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn all_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(entries) = fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    files.push((path, bytes));
                }
            }
        }
        // 目录枚举顺序不保证;比较「文件集合」前先固定顺序。
        files.sort_by(|left, right| left.0.cmp(&right.0));
        files
    }

    fn words(store: &LoadReport, key: &str) -> Vec<String> {
        Consolidator::restore(store.state.clone())
            .snapshot()
            .global()
            .words(key)
            .iter()
            .map(|word| word.word.clone())
            .collect()
    }

    /// 测试专用:用当前保护器重写一份合法的额度账本。
    fn rewrite_budget_for_test(
        store: &MemoryStore,
        reserved: u64,
        committed_generation: u64,
        limit: u64,
    ) {
        let manifest = store.read_manifest(None).unwrap().unwrap();
        let budget = InvocationBudget {
            store_id: manifest.store_id,
            key_generation: manifest.key_generation,
            limit,
            reserved,
            committed_generation,
            deletion_epoch: manifest.deletion_epoch,
        };
        let sealed = store.seal_budget(&budget).unwrap();
        write_atomically(&store.dir().join(BUDGET_FILE), &sealed, false).unwrap();
    }

    fn ledger_for_test(store: &MemoryStore) -> InvocationBudget {
        let bytes = fs::read(store.dir().join(BUDGET_FILE)).unwrap();
        assert_eq!(&bytes[..8], &LEDGER_WRAP_MAGIC, "账本必须是独立封装");
        assert_ne!(&bytes[..8], &ENVELOPE_MAGIC, "账本不得是正文 GCM 信封");
        let plain = store.protector.open_ledger(&bytes).unwrap();
        InvocationBudget::decode(&plain).unwrap()
    }

    /// 计数保护器:每次正文 `seal_bound` 之前都必须能从磁盘读到充足额度。
    struct CountingProtector {
        inner: EnvelopeProtector<super::test_support::TestAead>,
        dir: PathBuf,
        observed: Arc<std::sync::Mutex<Vec<InvocationBudget>>>,
        calls: Arc<std::sync::atomic::AtomicU64>,
    }

    impl CountingProtector {
        fn new(
            dir: PathBuf,
            key: u8,
        ) -> (
            Self,
            Arc<std::sync::Mutex<Vec<InvocationBudget>>>,
            Arc<std::sync::atomic::AtomicU64>,
        ) {
            let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
            (
                Self {
                    inner: envelope(key),
                    dir,
                    observed: Arc::clone(&observed),
                    calls: Arc::clone(&calls),
                },
                observed,
                calls,
            )
        }

        fn observe_before_body(&self) {
            let bytes = fs::read(self.dir.join(BUDGET_FILE)).expect("正文封装前必须已存在额度账本");
            let plain = self
                .inner
                .open_ledger(&bytes)
                .expect("正文封装前额度账本必须可认证");
            let budget = InvocationBudget::decode(&plain).expect("正文封装前额度账本必须可解码");
            assert!(
                budget.reserved <= budget.limit,
                "正文封装前额度必须充足: reserved={} limit={}",
                budget.reserved,
                budget.limit
            );
            self.observed
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(budget);
            self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    impl PayloadProtector for CountingProtector {
        fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.seal(payload)
        }

        fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.open(payload)
        }

        fn seal_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            self.inner.seal_scoped(scope, payload)
        }

        fn open_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            self.inner.open_scoped(scope, payload)
        }

        fn seal_bound(&self, ctx: &EnvelopeContext, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.observe_before_body();
            self.inner.seal_bound(ctx, payload)
        }

        fn open_bound(
            &self,
            expected: &EnvelopeExpectation,
            payload: &[u8],
        ) -> Result<BoundPlaintext, StoreError> {
            self.inner.open_bound(expected, payload)
        }

        fn seal_ledger(&self, record: &[u8]) -> Result<Vec<u8>, StoreError> {
            // 独立账本封装不计入正文调用。
            self.inner.seal_ledger(record)
        }

        fn open_ledger(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.open_ledger(payload)
        }

        fn preflight(&self) -> Result<(), StoreError> {
            self.inner.preflight()
        }
    }

    /// 模拟「必须有一份生产密钥」的保护器:密钥绑定可在线丢失。
    struct KeyLossProtector {
        inner: EnvelopeProtector<super::test_support::TestAead>,
        binding: Arc<std::sync::Mutex<Option<KeyBinding>>>,
    }

    impl KeyLossProtector {
        fn new(key: u8, binding: Arc<std::sync::Mutex<Option<KeyBinding>>>) -> Self {
            Self {
                inner: envelope(key),
                binding,
            }
        }

        fn binding(&self) -> Option<KeyBinding> {
            *self
                .binding
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        }
    }

    impl PayloadProtector for KeyLossProtector {
        fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.seal(payload)
        }

        fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.open(payload)
        }

        fn seal_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            self.inner.seal_scoped(scope, payload)
        }

        fn open_scoped(
            &self,
            scope: ProtectionScope,
            payload: &[u8],
        ) -> Result<Vec<u8>, StoreError> {
            self.inner.open_scoped(scope, payload)
        }

        fn seal_bound(&self, ctx: &EnvelopeContext, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.seal_bound(ctx, payload)
        }

        fn open_bound(
            &self,
            expected: &EnvelopeExpectation,
            payload: &[u8],
        ) -> Result<BoundPlaintext, StoreError> {
            self.inner.open_bound(expected, payload)
        }

        fn seal_ledger(&self, record: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.seal_ledger(record)
        }

        fn open_ledger(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            self.inner.open_ledger(payload)
        }

        fn initialize_key(
            &self,
            store_id: [u8; STORE_ID_LEN],
            key_generation: u64,
        ) -> Result<KeyBinding, StoreError> {
            if let Some(binding) = self.binding() {
                return Ok(binding);
            }
            let proposed = KeyBinding {
                store_id,
                key_generation: key_generation.max(1),
            };
            *self
                .binding
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(proposed);
            Ok(proposed)
        }

        fn key_binding(&self) -> Result<Option<KeyBinding>, StoreError> {
            Ok(self.binding())
        }

        fn key_required(&self) -> bool {
            true
        }

        fn preflight(&self) -> Result<(), StoreError> {
            self.inner.preflight()
        }
    }

    fn assert_no_plaintext(dir: &Path) {
        let sentinel = SENTINEL.as_bytes();
        for (path, bytes) in all_files(dir) {
            assert!(
                !bytes
                    .windows(sentinel.len())
                    .any(|window| window == sentinel),
                "明文标记出现在 {}",
                path.display()
            );
            assert!(
                !bytes.windows(8).any(|window| window == b"LYMEMSNP"),
                "快照明文魔数出现在 {}",
                path.display()
            );
            assert!(
                !bytes.windows(8).any(|window| window == b"LYMEMTMB"),
                "墓碑明文魔数出现在 {}",
                path.display()
            );
            assert!(
                !bytes.windows(8).any(|window| window == b"LYMEMMF3"),
                "清单明文魔数出现在 {}",
                path.display()
            );
        }
    }

    #[test]
    fn save_load_roundtrip_rotates_two_slots() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, first) = state_with_word("你");
        let first_save = store.save(&first).unwrap();

        let revision = first.revision;
        let mut state = first.clone();
        state.revision = revision.next();
        let second_save = store.save(&state).unwrap();
        assert_ne!(first_save.slot, second_save.slot, "每次保存切换到另一槽");

        let report = store.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.recovery, None);
        assert_eq!(report.slot, Some(second_save.slot));
        assert_eq!(report.revision, revision.next());
        assert!(report.tombstones_loaded);

        let restored = Consolidator::restore(report.state);
        assert_eq!(restored.snapshot().global().words("ni").len(), 1);
    }

    #[test]
    fn corrupt_active_slot_falls_back_to_previous_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, first) = state_with_word("你");
        let first_save = store.save(&first).unwrap();

        let mut second = first.clone();
        second.revision = first.revision.next();
        let second_save = store.save(&second).unwrap();
        assert_ne!(first_save.slot, second_save.slot);

        let active_path = store.dir().join(second_save.slot.file_name());
        fs::write(&active_path, b"corrupt").unwrap();

        let report = store.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.recovery, Some(RecoveryReason::ActiveSlotCorrupt));
        assert_eq!(report.slot, Some(first_save.slot));
        let restored = Consolidator::restore(report.state);
        assert_eq!(restored.snapshot().global().words("ni")[0].word, "你");
    }

    #[test]
    fn both_slots_corrupt_degrade_to_empty_state_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();
        for slot in [Slot::A, Slot::B] {
            let path = store.dir().join(slot.file_name());
            if path.exists() {
                fs::write(path, b"broken").unwrap();
            }
        }
        let before = all_files(store.dir());

        let report = store.load();
        assert_eq!(report.degraded, Some(DegradedReason::BothSnapshotsCorrupt));
        assert!(report.state.events.is_empty());
        assert_eq!(report.slot, None);
        // 证据不可信:本进程内绝不再写,绝不用空库覆盖旧库。
        assert!(store.is_blocked());
        assert_eq!(store.save(&state), Err(StoreError::Disabled));
        assert_eq!(all_files(store.dir()), before, "损坏证据绝不能被改写");
    }

    #[test]
    fn an_unreadable_snapshot_is_never_treated_as_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();

        // 把当前快照文件替换成同名目录:路径确实存在,但读取必然失败。
        let slot = store.active_slot();
        let path = store.dir().join(slot.file_name());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let before = all_files(store.dir());

        let report = store.load();
        assert!(
            matches!(
                report.degraded,
                Some(DegradedReason::StorageUnreadable)
                    | Some(DegradedReason::BothSnapshotsCorrupt)
            ),
            "不可读快照绝不能被当成空库: {:?}",
            report.degraded
        );
        assert!(report.state.events.is_empty());
        assert!(store.is_blocked());
        assert_eq!(store.save(&state), Err(StoreError::Disabled));
        assert_eq!(all_files(store.dir()), before, "读取失败也绝不能改写证据");
    }

    #[test]
    fn corrupt_tombstones_degrade_instead_of_exposing_stale_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();
        fs::write(store.dir().join(TOMBSTONES_FILE), b"tampered").unwrap();
        let before = all_files(store.dir());

        let report = store.load();
        assert_eq!(report.degraded, Some(DegradedReason::TombstonesCorrupt));
        assert!(report.state.events.is_empty());
        assert!(!report.tombstones_loaded);
        assert!(store.is_blocked());
        assert_eq!(store.save(&state), Err(StoreError::Disabled));
        assert_eq!(all_files(store.dir()), before, "加载失败绝不能改写证据");
    }

    #[test]
    fn missing_tombstones_with_an_existing_store_are_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, first) = state_with_word("你");
        store.save(&first).unwrap();
        let mut second = first.clone();
        second.revision = first.revision.next();
        store.save(&second).unwrap();
        fs::remove_file(store.dir().join(TOMBSTONES_FILE)).unwrap();
        let before = all_files(store.dir());

        let report = store.load();
        assert_eq!(
            report.degraded,
            Some(DegradedReason::DeletionBaselineMissing),
            "缺墓碑配旧槽必须隔离,绝不默认空墓碑"
        );
        assert!(report.state.events.is_empty());
        assert!(store.is_blocked());
        assert_eq!(store.save(&second), Err(StoreError::Disabled));
        assert_eq!(all_files(store.dir()), before);
        assert!(
            !store.dir().join(TOMBSTONES_FILE).exists(),
            "绝不自动补写空墓碑"
        );
    }

    #[test]
    fn rolled_back_tombstones_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (mut consolidator, first) = state_with_word("你");
        store.save(&first).unwrap();
        let old_tombstones = fs::read(store.dir().join(TOMBSTONES_FILE)).unwrap();

        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: "你".to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();
        // 回滚到删除前的墓碑:删除基线必须立刻被识别。
        fs::write(store.dir().join(TOMBSTONES_FILE), old_tombstones).unwrap();
        let before = all_files(store.dir());

        let report = store.load();
        assert!(
            matches!(
                report.degraded,
                Some(DegradedReason::DeletionBaselineMissing)
                    | Some(DegradedReason::TombstonesCorrupt)
            ),
            "删除基线回滚必须隔离: {:?}",
            report.degraded
        );
        assert!(report.state.events.is_empty(), "绝不暴露可能已删的内容");
        assert!(store.is_blocked());
        assert!(store.save(&first).is_err());
        assert_eq!(all_files(store.dir()), before);
    }

    #[test]
    fn corrupt_commit_manifest_quarantines_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, first) = state_with_word("你");
        store.save(&first).unwrap();
        fs::write(store.dir().join(METADATA_FILE), b"bad").unwrap();
        let before = all_files(store.dir());

        let report = store.load();
        assert_eq!(report.degraded, Some(DegradedReason::CommitManifestInvalid));
        assert!(report.state.events.is_empty());
        assert!(store.is_blocked());
        assert_eq!(store.save(&first), Err(StoreError::Disabled));
        assert_eq!(all_files(store.dir()), before);
    }

    #[test]
    fn manifest_authentication_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x31);
        let (_, first) = state_with_word("你");
        store.save(&first).unwrap();

        let path = store.dir().join(METADATA_FILE);
        let mut bytes = fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x01;
        fs::write(&path, &bytes).unwrap();

        let report = store.load();
        assert_eq!(report.degraded, Some(DegradedReason::CommitManifestInvalid));
        assert!(store.is_blocked());
    }

    #[test]
    fn revoked_and_deleted_memory_does_not_resurrect_from_the_backup_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);

        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, "你"));
        consolidator.enqueue_stable(word_event(2, "好"));
        consolidator.step(MAX_STABLE_QUEUE);
        let with_both = consolidator.export_state();
        let backup_save = store.save(&with_both).unwrap();

        consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(1) });
        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: "好".to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        let cleaned = consolidator.export_state();
        let primary_save = store.save(&cleaned).unwrap();
        assert_ne!(backup_save.slot, primary_save.slot);

        // 主槽损坏 → 回退到仍含旧事件与旧快照的备槽。
        fs::write(
            store.dir().join(primary_save.slot.file_name()),
            b"truncated",
        )
        .unwrap();
        let report = store.load();
        assert_eq!(report.recovery, Some(RecoveryReason::ActiveSlotCorrupt));
        assert_eq!(report.slot, Some(backup_save.slot));

        let restored = Consolidator::restore(report.state);
        assert!(
            restored.snapshot().global().words("ni").is_empty(),
            "墓碑必须先否决备槽里的旧事实"
        );
        assert!(restored.tombstones().revokes(commit(1)));
        assert!(restored.snapshot().is_empty());
    }

    #[test]
    fn revoke_then_immediate_restart_never_resurrects() {
        let dir = tempfile::tempdir().unwrap();
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, SENTINEL));
        consolidator.enqueue_stable(word_event(2, "保留"));
        consolidator.step(MAX_STABLE_QUEUE);
        {
            let mut store = store_in(&dir);
            store.save(&consolidator.export_state()).unwrap();
            consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(1) });
            consolidator.step(MAX_STABLE_QUEUE);
            store.save(&consolidator.export_state()).unwrap();
        }
        // 立刻重启一个全新实例:撤回必须已经生效。
        let report = store_in(&dir).load();
        assert_eq!(report.degraded, None);
        let restored = Consolidator::restore(report.state);
        assert!(restored.tombstones().revokes(commit(1)));
        let visible: Vec<String> = restored
            .snapshot()
            .global()
            .words("ni")
            .iter()
            .map(|word| word.word.clone())
            .collect();
        assert_eq!(visible, vec!["保留".to_owned()]);
    }

    #[test]
    fn only_sealed_bytes_and_expected_files_reach_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut store =
            MemoryStore::with_protector(dir.path().join("memory"), Box::new(XorProtector(0x5a)));
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();

        // 首次保存写入非当前槽(初始为 A),不覆盖任何旧数据。
        assert_eq!(
            names_in(store.dir()),
            [
                BUDGET_FILE.to_owned(),
                LOCK_FILE.to_owned(),
                METADATA_FILE.to_owned(),
                SNAPSHOT_B_FILE.to_owned(),
                TOMBSTONES_FILE.to_owned(),
            ]
        );

        // 快照文件被 XOR 封装,原始魔数不会出现在磁盘上。
        let raw = fs::read(store.dir().join(SNAPSHOT_B_FILE)).unwrap();
        assert!(!raw.windows(8).any(|window| window == b"LYMEMSNP"));
        assert!(raw.iter().any(|&byte| byte != 0));

        let report = store.load();
        assert_eq!(report.degraded, None);
        let restored = Consolidator::restore(report.state);
        assert_eq!(restored.snapshot().global().words("ni")[0].word, "你");
    }

    #[test]
    fn authenticated_envelope_never_leaks_the_privacy_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x5a);
        let (_, state) = state_with_word(SENTINEL);
        store.save(&state).unwrap();

        assert_no_plaintext(store.dir());
        // 命名临时文件也不得残留。
        for name in names_in(store.dir()) {
            assert!(
                [
                    BUDGET_FILE,
                    METADATA_FILE,
                    SNAPSHOT_A_FILE,
                    SNAPSHOT_B_FILE,
                    TOMBSTONES_FILE,
                    KEY_FILE,
                    LOCK_FILE,
                ]
                .contains(&name.as_str()),
                "意外的残留文件: {name}"
            );
        }
    }

    #[test]
    fn a_single_flipped_ciphertext_byte_is_rejected_and_the_good_slot_survives() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x11);
        let (_, first) = state_with_word("你");
        let backup = store.save(&first).unwrap();
        let mut second = first.clone();
        second.revision = first.revision.next();
        let active = store.save(&second).unwrap();
        assert_ne!(backup.slot, active.slot);

        let active_path = store.dir().join(active.slot.file_name());
        let good_path = store.dir().join(backup.slot.file_name());
        let good_bytes = fs::read(&good_path).unwrap();
        let mut tampered = fs::read(&active_path).unwrap();
        let middle = tampered.len() / 2;
        tampered[middle] ^= 0x01;
        fs::write(&active_path, &tampered).unwrap();

        let report = store.load();
        assert_eq!(report.recovery, Some(RecoveryReason::ActiveSlotCorrupt));
        assert_eq!(report.slot, Some(backup.slot));
        assert_eq!(report.degraded, None);
        assert_eq!(
            fs::read(&good_path).unwrap(),
            good_bytes,
            "加载恢复不得改写唯一完好的槽位"
        );

        // 恢复后的下一次保存必须写到损坏槽,绝不再覆盖唯一好副本。
        let mut recovered = report.state.clone();
        recovered.revision = report.revision.next();
        let saved = store.save(&recovered).unwrap();
        assert_eq!(saved.slot, active.slot);
        assert_eq!(
            fs::read(&good_path).unwrap(),
            good_bytes,
            "恢复后的写盘不得覆盖唯一完好槽位"
        );
        assert_ne!(fs::read(&active_path).unwrap(), tampered);
    }

    #[test]
    fn truncation_version_scope_and_binding_changes_are_rejected() {
        let protector = envelope(0x22);
        let context = EnvelopeContext {
            store_id: [7u8; STORE_ID_LEN],
            key_generation: 1,
            commit_generation: 3,
            nonce_counter: 9,
            scope: ProtectionScope::Snapshot,
            slot: Some(Slot::A),
        };
        let sealed = protector.seal_bound(&context, b"payload").unwrap();
        let expectation = EnvelopeExpectation {
            store_id: Some([7u8; STORE_ID_LEN]),
            key_generation: Some(1),
            scope: ProtectionScope::Snapshot,
            slot: Some(Slot::A),
        };
        let opened = protector.open_bound(&expectation, &sealed).unwrap();
        assert_eq!(opened.payload, b"payload");
        assert!(opened.authenticated);
        assert_eq!(opened.context, context);

        let mut truncated = sealed.clone();
        truncated.pop();
        assert_eq!(
            protector.open_bound(&expectation, &truncated).err(),
            Some(StoreError::Protection)
        );

        // 改版本号(即使只改 1 位)必须拒绝,不得降级解析。
        let mut downgraded = sealed.clone();
        downgraded[8] ^= 0x01;
        assert_eq!(
            protector.open_bound(&expectation, &downgraded).err(),
            Some(StoreError::Protection)
        );

        // 改 AAD 里的 nonce / 长度同样必须被认证标签拒绝。
        let nonce_at = ENVELOPE_HEADER_LEN + ENVELOPE_BINDING_LEN;
        let mut nonce = sealed.clone();
        nonce[nonce_at] ^= 0x80;
        assert_eq!(
            protector.open_bound(&expectation, &nonce).err(),
            Some(StoreError::Protection)
        );
        let mut length = sealed.clone();
        length[12] ^= 0x01;
        assert_eq!(
            protector.open_bound(&expectation, &length).err(),
            Some(StoreError::Protection)
        );

        // 跨库 / 跨槽 / 跨代 重放:绑定字节在 AAD 里,必须被拒绝。
        let mut foreign_store = sealed.clone();
        foreign_store[ENVELOPE_HEADER_LEN] ^= 0x01;
        assert_eq!(
            protector.open_bound(&expectation, &foreign_store).err(),
            Some(StoreError::Protection)
        );
        let mut foreign_slot = sealed.clone();
        foreign_slot[ENVELOPE_HEADER_LEN + 41] = 1;
        assert_eq!(
            protector.open_bound(&expectation, &foreign_slot).err(),
            Some(StoreError::Protection)
        );
        let mut foreign_generation = sealed.clone();
        foreign_generation[ENVELOPE_HEADER_LEN + 24] ^= 0x01;
        assert_eq!(
            protector
                .open_bound(&expectation, &foreign_generation)
                .err(),
            Some(StoreError::Protection)
        );

        // 用途作用域绑定:快照密文不能当墓碑/清单密文用。
        for scope in [ProtectionScope::Tombstones, ProtectionScope::Manifest] {
            let cross = EnvelopeExpectation {
                store_id: Some([7u8; STORE_ID_LEN]),
                key_generation: Some(1),
                scope,
                slot: None,
            };
            assert_eq!(
                protector.open_bound(&cross, &sealed).err(),
                Some(StoreError::Protection)
            );
        }
    }

    #[test]
    fn every_seal_uses_a_unique_nonce_and_round_trips() {
        let protector = envelope(0x44);
        let first = protector
            .seal_scoped(ProtectionScope::Snapshot, b"same payload")
            .unwrap();
        let second = protector
            .seal_scoped(ProtectionScope::Snapshot, b"same payload")
            .unwrap();
        assert_ne!(first, second, "相同明文每次封装必须使用新 nonce");
        let nonce_at = ENVELOPE_HEADER_LEN + ENVELOPE_BINDING_LEN;
        assert_ne!(
            first[nonce_at..nonce_at + ENVELOPE_NONCE_LEN],
            second[nonce_at..nonce_at + ENVELOPE_NONCE_LEN],
            "每次封装必须换 nonce"
        );
        assert_eq!(
            protector
                .open_scoped(ProtectionScope::Snapshot, &first)
                .unwrap(),
            b"same payload"
        );
        assert_eq!(
            protector
                .open_scoped(ProtectionScope::Snapshot, &second)
                .unwrap(),
            b"same payload"
        );
    }

    #[test]
    fn empty_payload_is_authenticated_and_round_trips() {
        let protector = envelope(0x45);
        for scope in [
            ProtectionScope::Snapshot,
            ProtectionScope::Tombstones,
            ProtectionScope::Manifest,
        ] {
            let sealed = protector.seal_scoped(scope, b"").unwrap();
            assert_eq!(sealed.len(), ENVELOPE_PREFIX_LEN + ENVELOPE_TAG_LEN);
            assert_eq!(protector.open_scoped(scope, &sealed).unwrap(), b"");
            let mut tampered = sealed.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x01;
            assert_eq!(
                protector.open_scoped(scope, &tampered).err(),
                Some(StoreError::Protection)
            );
        }
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        let hex = |bytes: [u8; 32]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        assert_eq!(
            hex(sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(sha256::digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn create_only_files_never_overwrite_an_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("create-only.bin");
        assert_eq!(
            sys::create_new_file(&path, b"winner").unwrap(),
            CreateOutcome::Created
        );
        assert_eq!(
            sys::create_new_file(&path, b"loser").unwrap(),
            CreateOutcome::Exists
        );
        assert_eq!(fs::read(&path).unwrap(), b"winner");
    }

    #[test]
    fn cross_session_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();

        let lock_path = store.dir().join(LOCK_FILE);
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().unwrap();

        let mut second = store_in(&dir);
        assert_eq!(second.save(&state), Err(StoreError::Locked));
        assert_eq!(
            second.load().degraded,
            Some(DegradedReason::StorageUnreadable),
            "失锁时绝不假装读到了完整状态"
        );

        holder.unlock().unwrap();
        drop(holder);
        assert!(second.load().degraded.is_none());
        second.save(&state).unwrap();
    }

    #[test]
    fn stale_writer_is_refused_after_another_instance_commits() {
        let dir = tempfile::tempdir().unwrap();
        let (mut consolidator, first) = state_with_word("你");
        let mut writer = store_in(&dir);
        writer.save(&first).unwrap();

        let mut stale = store_in(&dir);
        assert_eq!(stale.load().degraded, None);

        consolidator.enqueue_stable(word_event(2, "好"));
        consolidator.step(MAX_STABLE_QUEUE);
        let newer = consolidator.export_state();
        writer.save(&newer).unwrap();

        // 陈旧实例必须拒绝写盘,绝不用旧状态覆盖更新的删除结果。
        assert_eq!(stale.save(&first), Err(StoreError::Disabled));
        assert!(stale.is_blocked());

        // 全新的、先加载再保存的实例不受影响。
        let mut reloaded = store_in(&dir);
        assert_eq!(reloaded.load().degraded, None);
        reloaded.save(&newer).unwrap();
    }

    #[test]
    fn an_unloaded_store_never_overwrites_existing_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();
        let before = all_files(store.dir());

        let mut blind = store_in(&dir);
        assert_eq!(blind.save(&state), Err(StoreError::Disabled));
        assert_eq!(all_files(store.dir()), before);
    }

    #[test]
    fn cross_store_replay_is_rejected() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let mut store_a = sealed_store(&dir_a, 0x71);
        let mut store_b = sealed_store(&dir_b, 0x71);
        let (_, first) = state_with_word("甲");
        store_a.save(&first).unwrap();
        let mut second = first.clone();
        second.revision = first.revision.next();
        let saved_b = store_b.save(&second).unwrap();
        assert_eq!(store_b.load().degraded, None);

        // 把 A 库的槽密文搬到 B 库:库标识绑定必须拒绝。
        let stolen = fs::read(store_a.dir().join(SNAPSHOT_B_FILE)).unwrap();
        fs::write(store_b.dir().join(saved_b.slot.file_name()), stolen).unwrap();

        let report = store_b.load();
        assert!(
            report.degraded.is_some() || report.recovery == Some(RecoveryReason::ActiveSlotCorrupt),
            "跨库重放必须被拒绝: {:?}",
            report.degraded
        );
        if let Some(degraded) = report.degraded {
            assert_eq!(degraded, DegradedReason::BothSnapshotsCorrupt);
            assert!(store_b.is_blocked());
        }

        // 只搬清单:库标识与墓碑不符,同样必须隔离。
        let dir_c = tempfile::tempdir().unwrap();
        let mut store_c = sealed_store(&dir_c, 0x71);
        let (_, state_c) = state_with_word("乙");
        store_c.save(&state_c).unwrap();
        let foreign_manifest = fs::read(store_a.dir().join(METADATA_FILE)).unwrap();
        fs::write(store_c.dir().join(METADATA_FILE), foreign_manifest).unwrap();
        let report = store_c.load();
        assert!(report.degraded.is_some());
        assert!(store_c.is_blocked());
    }

    #[test]
    fn oversized_manifest_is_rejected_before_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (_, state) = state_with_word("你");
        store.save(&state).unwrap();
        fs::write(
            store.dir().join(METADATA_FILE),
            vec![0x41u8; MANIFEST_MAX_BYTES + 1],
        )
        .unwrap();
        let report = store.load();
        assert_eq!(report.degraded, Some(DegradedReason::CommitManifestInvalid));
        assert!(store.is_blocked());
    }

    #[test]
    fn invocation_budget_reserves_before_sealing_and_blocks_at_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        // 一次提交预留 3 次;上限 4 允许首提交,第二次预留 6 即耗尽。
        store.set_nonce_budget_for_test(4);
        let (_, first) = state_with_word("你");
        let saved = store.save(&first).unwrap();
        assert_eq!(saved.budget_reserved, INVOCATIONS_PER_COMMIT);
        assert_eq!(store.nonce_counter(), INVOCATIONS_PER_COMMIT);
        assert_eq!(store.commit_generation(), 1);

        let mut second = first.clone();
        second.revision = first.revision.next();
        assert_eq!(
            store.save(&second),
            Err(StoreError::KeyRotationRequired),
            "额度在封装前预留;不足一次提交必须换钥而不是少算"
        );
        assert!(store.is_blocked());

        // 预留序号跨重启累积,绝不重启清零。
        let fresh = store_in(&dir);
        assert_eq!(fresh.load().degraded, None);
        assert_eq!(fresh.nonce_counter(), INVOCATIONS_PER_COMMIT);
        assert_eq!(fresh.commit_generation(), 1);
    }

    #[test]
    fn budget_is_reserved_before_sealing_and_interrupted_commits_still_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x61);
        let (_, first) = state_with_word(SENTINEL);
        store.set_test_fault(TestFault::StopAfterBudgetReservation);
        assert_eq!(store.save(&first), Err(StoreError::Io));

        // 额度预留已落盘,但正文墓碑/快照/清单一个都没有。
        assert!(store.dir().join(BUDGET_FILE).is_file());
        assert!(!store.dir().join(TOMBSTONES_FILE).exists());
        assert!(!store.dir().join(METADATA_FILE).exists());
        assert!(!store.dir().join(SNAPSHOT_A_FILE).exists());
        assert!(!store.dir().join(SNAPSHOT_B_FILE).exists());
        assert_no_plaintext(store.dir());

        let mut fresh = sealed_store(&dir, 0x61);
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.budget_reserved, INVOCATIONS_PER_COMMIT);
        assert!(report.state.events.is_empty());

        // 下一次提交从已计耗的额度继续,而不是把中断当成没发生。
        let saved = fresh.save(&first).unwrap();
        assert!(saved.durability.is_power_loss_verified());
        assert_eq!(saved.budget_reserved, 2 * INVOCATIONS_PER_COMMIT);
        assert_no_plaintext(fresh.dir());
    }

    #[test]
    fn budget_corruption_or_rollback_requires_key_rotation_and_never_writes() {
        for mode in 0..4 {
            let dir = tempfile::tempdir().unwrap();
            let key = 0x62 + mode as u8;
            let mut store = sealed_store(&dir, key);
            let (_, first) = state_with_word("你");
            store.save(&first).unwrap();
            let old_budget = fs::read(store.dir().join(BUDGET_FILE)).unwrap();
            let mut second = first.clone();
            second.revision = first.revision.next();
            store.save(&second).unwrap();

            let budget_path = store.dir().join(BUDGET_FILE);
            match mode {
                0 => fs::remove_file(&budget_path).unwrap(),
                1 => fs::write(&budget_path, b"not a ledger").unwrap(),
                2 => {
                    let mut bytes = fs::read(&budget_path).unwrap();
                    let last = bytes.len() - 1;
                    bytes[last] ^= 0x80;
                    fs::write(&budget_path, bytes).unwrap();
                }
                _ => fs::write(&budget_path, &old_budget).unwrap(),
            }
            let before = all_files(store.dir());
            let mut fresh = sealed_store(&dir, key);
            let report = fresh.load();
            assert_eq!(
                report.degraded,
                Some(DegradedReason::InvocationBudgetInvalid),
                "mode {mode} 额度损坏/回滚必须隔离"
            );
            assert!(report.state.events.is_empty());
            assert!(fresh.is_blocked());
            assert_eq!(
                fresh.save(&second),
                Err(StoreError::KeyRotationRequired),
                "mode {mode} 必须明确要求换钥"
            );
            assert_eq!(all_files(store.dir()), before, "mode {mode} 绝不能被改写");
        }
    }

    #[test]
    fn budget_exhaustion_refuses_before_any_new_seal_and_reports_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x63);
        store.set_nonce_budget_for_test(INVOCATIONS_PER_COMMIT);
        let (_, first) = state_with_word("保留");
        let saved = store.save(&first).unwrap();
        assert_eq!(saved.budget_reserved, INVOCATIONS_PER_COMMIT);
        let before = all_files(store.dir());

        let mut second = first.clone();
        second.revision = first.revision.next();
        assert_eq!(
            store.save(&second),
            Err(StoreError::KeyRotationRequired),
            "额度耗尽必须在封装前拒绝"
        );
        assert_eq!(all_files(store.dir()), before, "耗尽时绝不写任何新工件");
        assert!(store.is_blocked());

        let mut fresh = sealed_store(&dir, 0x63);
        let report = fresh.load();
        assert_eq!(
            report.degraded,
            Some(DegradedReason::InvocationBudgetExhausted)
        );
        assert!(fresh.is_blocked());
        assert!(fresh.save(&second).is_err());
    }

    #[test]
    fn directory_flush_failure_never_issues_an_ack_and_recovers_without_loss() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x64);
        let (_, first) = state_with_word(SENTINEL);
        store.set_test_fault(TestFault::DirectoryFlushFailure);
        assert!(store.save(&first).is_err(), "目录刷写失败不能返回成功 ACK");
        assert!(store.is_blocked());
        assert!(!store.dir().join(METADATA_FILE).exists());
        assert_no_plaintext(store.dir());

        // 零账发布阶段的目录刷写失败不产生正文预留;恢复后第一次提交
        // 只从零账继续预留 3 次,绝不因失败退化成更多额度。
        let mut fresh = sealed_store(&dir, 0x64);
        assert_eq!(fresh.load().degraded, None);
        let saved = fresh.save(&first).unwrap();
        assert!(saved.durability.is_power_loss_verified());
        assert_eq!(saved.budget_reserved, INVOCATIONS_PER_COMMIT);
        assert_no_plaintext(fresh.dir());
    }

    #[test]
    fn ledger_is_independent_versioned_record_and_reports_generations() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x67);
        let (_, first) = state_with_word("保留");
        let saved = store.save_at(&first, 7).unwrap();
        assert_eq!(saved.included_deletion_epoch, 7);
        assert_eq!(saved.included_epoch, 7);
        assert_eq!(saved.commit_generation, 1);
        assert_eq!(saved.key_generation, 1);
        assert_eq!(saved.store_generation, 1);
        assert!(saved.durability.is_power_loss_verified());

        // 账本是版本化独立记录:外层魔数不是正文 GCM 信封。
        let bytes = fs::read(store.dir().join(BUDGET_FILE)).unwrap();
        assert_eq!(&bytes[..8], &LEDGER_WRAP_MAGIC);
        assert_ne!(&bytes[..8], &ENVELOPE_MAGIC);
        let ledger = ledger_for_test(&store);
        assert_eq!(ledger.reserved, INVOCATIONS_PER_COMMIT);
        assert_eq!(ledger.committed_generation, 1);
        assert_eq!(ledger.deletion_epoch, 7);

        let loaded = store.load();
        assert_eq!(loaded.degraded, None);
        assert_eq!(loaded.included_deletion_epoch, 7);
        assert_eq!(loaded.included_epoch, 7);
        assert_eq!(loaded.commit_generation, 1);
        assert_eq!(loaded.key_generation, 1);
        assert_eq!(loaded.store_generation, 1);
        assert_eq!(loaded.durability, DurabilityAckLevel::ProcessCrashSafe);
        assert!(!loaded.isolation_marker);

        // 旧 save 适配器绝不重置已确认删除水位。
        let mut second = first.clone();
        second.revision = first.revision.next();
        let saved = store.save(&second).unwrap();
        assert_eq!(saved.included_deletion_epoch, 7);
        assert_eq!(saved.commit_generation, 2);
        assert_eq!(ledger_for_test(&store).deletion_epoch, 7);

        // 显式回退删除代必须拒绝。
        let mut third = second.clone();
        third.revision = second.revision.next();
        assert_eq!(store.save_at(&third, 6), Err(StoreError::Disabled));
        assert!(store.is_blocked());
    }

    #[test]
    fn interrupted_reservation_never_commits_the_new_deletion_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x6f);
        let (_, first) = state_with_word("保留");
        store.save_at(&first, 2).unwrap();
        let mut second = first.clone();
        second.revision = first.revision.next();
        store.set_test_fault(TestFault::StopAfterBudgetReservation);
        assert_eq!(store.save_at(&second, 9), Err(StoreError::Io));

        // 预留账本只记上一已确认删除代;新删除代必须等清单与末账都成功。
        let ledger = ledger_for_test(&store);
        assert_eq!(ledger.reserved, 2 * INVOCATIONS_PER_COMMIT);
        assert_eq!(ledger.committed_generation, 1);
        assert_eq!(ledger.deletion_epoch, 2);
        let mut fresh = sealed_store(&dir, 0x6f);
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.commit_generation, 1);
        assert_eq!(report.included_deletion_epoch, 2);
        let mut next = report.state.clone();
        next.revision = report.revision.next();
        let saved = fresh.save_at(&next, 9).unwrap();
        assert_eq!(saved.included_deletion_epoch, 9);
        assert_eq!(saved.commit_generation, 2);
        assert_eq!(ledger_for_test(&fresh).deletion_epoch, 9);
    }

    #[test]
    fn counting_protector_sees_durable_three_invocation_lease_before_each_body_seal() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory");
        let (protector, observed, calls) = CountingProtector::new(memory.clone(), 0x68);
        let mut store = MemoryStore::with_protector(memory, Box::new(protector));
        store.set_nonce_budget_for_test(12);
        let (_, first) = state_with_word("保留");
        store.save(&first).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 3);
        {
            let seen = observed.lock().unwrap();
            assert_eq!(seen.len(), 3);
            for budget in seen.iter() {
                assert_eq!(budget.reserved, INVOCATIONS_PER_COMMIT);
                assert_eq!(budget.limit, 12);
                assert!(budget.reserved <= budget.limit);
            }
        }

        let mut second = first.clone();
        second.revision = first.revision.next();
        store.save(&second).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 6);
        {
            let seen = observed.lock().unwrap();
            assert_eq!(seen.len(), 6);
            for budget in seen[3..].iter() {
                assert_eq!(budget.reserved, 2 * INVOCATIONS_PER_COMMIT);
                assert_eq!(budget.limit, 12);
            }
        }
    }

    #[test]
    fn first_ledger_publication_boundaries_recover_without_key_or_body() {
        for (fault, ledger_should_exist) in [
            (TestFault::StopBeforeFirstLedgerPublication, false),
            (TestFault::StopAfterFirstLedgerPublication, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = sealed_store(&dir, 0x69);
            let (_, first) = state_with_word("保留");
            store.set_test_fault(fault);
            assert!(store.save(&first).is_err(), "{fault:?} 必须无 ACK");
            assert!(!store.dir().join(METADATA_FILE).exists());
            assert!(!store.dir().join(TOMBSTONES_FILE).exists());
            assert!(!store.dir().join(SNAPSHOT_A_FILE).exists());
            assert!(!store.dir().join(SNAPSHOT_B_FILE).exists());
            if ledger_should_exist {
                let ledger = ledger_for_test(&store);
                assert_eq!(ledger.reserved, 0);
                assert_eq!(ledger.committed_generation, 0);
                assert_eq!(ledger.deletion_epoch, 0);
            } else {
                assert!(!store.dir().join(BUDGET_FILE).exists());
            }

            let mut fresh = sealed_store(&dir, 0x69);
            let report = fresh.load();
            assert_eq!(report.degraded, None);
            assert_eq!(report.budget_reserved, 0);
            let saved = fresh.save(&first).unwrap();
            assert_eq!(saved.budget_reserved, INVOCATIONS_PER_COMMIT);
            assert_no_plaintext(fresh.dir());
        }
    }

    #[test]
    fn final_ledger_failure_and_unproven_reservation_durability_fail_closed() {
        // 末账失败:清单可能已切换,但绝不返回成功 ACK;恢复后继续计耗。
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x6a);
        store.set_nonce_budget_for_test(12);
        let (_, first) = state_with_word("保留");
        store.save(&first).unwrap();
        let mut second = first.clone();
        second.revision = first.revision.next();
        store.set_test_fault(TestFault::FinalLedgerFailure);
        assert_eq!(store.save(&second), Err(StoreError::Io));
        let mut fresh = sealed_store(&dir, 0x6a);
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.commit_generation, 2);
        assert_eq!(report.included_deletion_epoch, 0);
        let mut recovered = report.state.clone();
        recovered.revision = report.revision.next();
        let saved = fresh.save(&recovered).unwrap();
        assert_eq!(saved.budget_reserved, 3 * INVOCATIONS_PER_COMMIT);

        // 预留耐久未证明(目录不支持刷写):拒绝正文封装,预留计耗不退款。
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x6b);
        store.set_nonce_budget_for_test(12);
        store.set_test_fault(TestFault::UnprovenReservationDurability);
        assert_eq!(store.save(&first), Err(StoreError::Io));
        assert!(store.is_blocked());
        assert!(!store.dir().join(METADATA_FILE).exists());
        assert!(!store.dir().join(TOMBSTONES_FILE).exists());
        let ledger = ledger_for_test(&store);
        assert_eq!(ledger.reserved, INVOCATIONS_PER_COMMIT);
        let recovered = ledger.reserved;
        let mut fresh = sealed_store(&dir, 0x6b);
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.budget_reserved, recovered);
        let saved = fresh.save(&first).unwrap();
        assert_eq!(saved.budget_reserved, recovered + INVOCATIONS_PER_COMMIT);
        assert_no_plaintext(fresh.dir());
    }

    #[test]
    fn isolation_marker_is_bound_locked_and_bad_marker_isolates() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x6c);
        let (_, first) = state_with_word("保留");
        store.save(&first).unwrap();
        assert!(!store.read_isolation_marker().unwrap());
        store.write_isolation_marker_at(5).unwrap();
        assert!(store.read_isolation_marker().unwrap());
        let marker = store.read_isolation_marker_record().unwrap().unwrap();
        assert!(!marker.legacy);
        assert!(marker.is_identity_bound());
        assert_eq!(marker.key_generation, 1);
        assert_eq!(marker.deletion_epoch, 5);

        // 坏标记不是「无标记」:加载必须隔离,且不得暴露或覆盖旧库。
        let path = store.dir().join(ISOLATION_MARKER_FILE);
        let bytes = fs::read(&path).unwrap();
        let mut tampered = bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x80;
        fs::write(&path, &tampered).unwrap();
        let bad = sealed_store(&dir, 0x6c);
        let report = bad.load();
        assert_eq!(
            report.degraded,
            Some(DegradedReason::IsolationMarkerInvalid)
        );
        assert!(report.state.events.is_empty());
        assert!(bad.is_blocked());

        // 删除坏标记后,新实例可以恢复并继续保存(失败隔离,不空库重建)。
        fs::remove_file(&path).unwrap();
        let mut recovered = sealed_store(&dir, 0x6c);
        let report = recovered.load();
        assert_eq!(report.degraded, None);
        assert!(!report.isolation_marker);
        let mut next = report.state.clone();
        next.revision = report.revision.next();
        recovered.save(&next).unwrap();

        // 旧服务写入的固定文本仍可识别;清除后明确 NotFound 才为无标记。
        fs::write(&path, LEGACY_ISOLATION_MARKER_BODY).unwrap();
        assert!(recovered.read_isolation_marker().unwrap());
        assert!(recovered.clear_isolation_marker().unwrap());
        assert!(!recovered.read_isolation_marker().unwrap());
        assert!(!recovered.clear_isolation_marker().unwrap());

        // 目录占位是坏标记,不是无标记。
        fs::create_dir(&path).unwrap();
        assert_eq!(recovered.read_isolation_marker(), Err(StoreError::Decode));
        fs::remove_dir(&path).unwrap();
    }

    #[test]
    fn lost_key_and_old_or_downgraded_ledger_are_read_only_until_rekey() {
        let dir = tempfile::tempdir().unwrap();
        let binding = Arc::new(std::sync::Mutex::new(None));
        let mut store = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(KeyLossProtector::new(0x6d, Arc::clone(&binding))),
        );
        let (_, first) = state_with_word("保留");
        store.save_at(&first, 3).unwrap();
        let before = all_files(store.dir());
        let ledger = ledger_for_test(&store);

        // 生产密钥丢失:有证据也必须保护层故障,绝不新建密钥/空库覆盖。
        *binding.lock().unwrap() = None;
        let lost = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(KeyLossProtector::new(0x6d, Arc::clone(&binding))),
        );
        let report = lost.load();
        assert_eq!(report.degraded, Some(DegradedReason::ProtectionUnavailable));
        assert!(report.state.events.is_empty());
        assert!(lost.is_blocked());
        assert_eq!(all_files(lost.dir()), before, "密钥丢失时不得改写任何证据");

        // 恢复密钥但删除账本:既有密钥缺账,只读待换钥。
        *binding.lock().unwrap() = Some(KeyBinding {
            store_id: ledger.store_id,
            key_generation: ledger.key_generation,
        });
        fs::remove_file(store.dir().join(BUDGET_FILE)).unwrap();
        let mut missing = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(KeyLossProtector::new(0x6d, Arc::clone(&binding))),
        );
        let report = missing.load();
        assert_eq!(
            report.degraded,
            Some(DegradedReason::InvocationBudgetInvalid)
        );
        assert!(missing.is_blocked());
        assert!(missing.save(&first).is_err());
        assert!(
            !missing.dir().join(BUDGET_FILE).exists(),
            "缺账不得补写零账"
        );

        // 旧不明额度格式:一律拒绝,绝不猜测或重置。
        fs::write(
            store.dir().join(BUDGET_FILE),
            b"LYBUDG02\x02\x00\x00\x00old-unknown-ledger",
        )
        .unwrap();
        let mut old = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(KeyLossProtector::new(0x6d, Arc::clone(&binding))),
        );
        assert_eq!(
            old.load().degraded,
            Some(DegradedReason::InvocationBudgetInvalid)
        );
        assert!(old.save(&first).is_err());
        assert_no_plaintext(store.dir());
    }

    #[test]
    fn budget_path_that_is_a_directory_is_unsupported_and_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory");
        fs::create_dir_all(&memory).unwrap();
        fs::create_dir(memory.join(BUDGET_FILE)).unwrap();
        let mut store = MemoryStore::with_protector(memory, Box::new(envelope(0x6e)));
        let (_, first) = state_with_word("保留");
        assert!(store.save(&first).is_err());
        assert!(store.is_blocked());
        assert!(!store.dir().join(METADATA_FILE).exists());
        assert!(!store.dir().join(TOMBSTONES_FILE).exists());
        let mut fresh = sealed_store(&dir, 0x6e);
        let report = fresh.load();
        assert_eq!(
            report.degraded,
            Some(DegradedReason::InvocationBudgetInvalid)
        );
        assert!(fresh.save(&first).is_err());
    }

    #[test]
    fn in_lock_generation_drift_is_rejected_before_any_ack() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x65);
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, "保留"));
        consolidator.enqueue_stable(word_event(2, "待删"));
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();
        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: "待删".to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();

        consolidator.enqueue_stable(word_event(3, "新"));
        consolidator.step(MAX_STABLE_QUEUE);
        let third = consolidator.export_state();
        store.set_test_fault(TestFault::DriftAfterBudgetReservation);
        assert_eq!(
            store.save(&third),
            Err(StoreError::Disabled),
            "锁内代漂移必须立刻拒绝提交"
        );
        assert!(store.is_blocked());

        let mut fresh = sealed_store(&dir, 0x65);
        let report = fresh.load();
        if let Some(reason) = report.degraded {
            assert!(matches!(
                reason,
                DegradedReason::CommitManifestInvalid
                    | DegradedReason::TombstonesCorrupt
                    | DegradedReason::BothSnapshotsCorrupt
                    | DegradedReason::DeletionBaselineMissing
                    | DegradedReason::InvocationBudgetInvalid
            ));
            assert!(fresh.is_blocked());
        } else {
            assert!(
                !words(&report, "ni").iter().any(|word| word == "待删"),
                "代漂移后的恢复绝不能复活已删词"
            );
            let mut next = report.state.clone();
            next.revision = report.revision.next();
            fresh.save(&next).unwrap();
        }
    }

    #[test]
    fn power_loss_after_each_durable_step_recovers_without_resurrection() {
        let faults = [
            TestFault::StopAfterBudgetReservation,
            TestFault::StopAfterTombstoneWrite,
            TestFault::StopAfterSnapshotWrite,
            TestFault::StopAfterManifestWrite,
        ];
        for (index, fault) in faults.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let key = 0x70 + index as u8;
            let mut store = sealed_store(&dir, key);
            store.set_nonce_budget_for_test(32);
            let mut consolidator = Consolidator::new();
            consolidator.enqueue_stable(word_event(1, "保留"));
            consolidator.enqueue_stable(word_event(2, "待删"));
            consolidator.step(MAX_STABLE_QUEUE);
            store.save(&consolidator.export_state()).unwrap();
            consolidator.enqueue_control(ControlCommand::DeleteWord {
                scope: lueying_memory::event::MemoryScope::Global,
                word: "待删".to_owned(),
            });
            consolidator.step(MAX_STABLE_QUEUE);
            store.save(&consolidator.export_state()).unwrap();
            consolidator.enqueue_stable(word_event(3, "新"));
            consolidator.step(MAX_STABLE_QUEUE);
            let third = consolidator.export_state();

            store.set_test_fault(fault);
            assert!(store.save(&third).is_err(), "{fault:?} 必须无 ACK");
            let mut fresh = sealed_store(&dir, key);
            let report = fresh.load();
            if report.degraded.is_some() {
                assert!(fresh.is_blocked(), "{fault:?} 降级必须锁写");
                assert!(report.state.events.is_empty(), "{fault:?} 降级不得暴露");
            } else {
                assert!(
                    !words(&report, "ni").iter().any(|word| word == "待删"),
                    "{fault:?} 恢复后复活了已删词"
                );
                let mut next = report.state.clone();
                next.revision = report.revision.next();
                fresh.save(&next).unwrap();
                let again = fresh.load();
                assert_eq!(again.degraded, None);
                assert!(!words(&again, "ni").iter().any(|word| word == "待删"));
            }
            assert_no_plaintext(dir.path());
        }
    }

    #[test]
    fn source_has_no_monotonic_nonce_claim_and_errors_never_carry_payload() {
        let source = include_str!("memory_store.rs");
        let forbidden = ["持久化", "单调的", " nonce"];
        assert!(!source.contains(&forbidden.concat()));
        assert!(!source.contains(&["self_test", "_allowance"].concat()));
        assert!(!source.contains(&["SELF_TEST_SEAL", "_ALLOWANCE"].concat()));
        assert!(source.contains("BCryptGenRandom"));
        assert!(source.contains("INVOCATION_BUDGET_LIMIT"));
        assert!(source.contains("DurabilityAckLevel"));

        for error in [
            StoreError::Io,
            StoreError::Protection,
            StoreError::Decode,
            StoreError::NoStore,
            StoreError::Disabled,
            StoreError::Locked,
            StoreError::KeyRotationRequired,
        ] {
            assert!(!format!("{error:?}").contains(SENTINEL));
        }
        let dir = tempfile::tempdir().unwrap();
        let store = sealed_store(&dir, 0x7f);
        assert!(!format!("{store:?}").contains(SENTINEL));
    }

    #[test]
    fn durability_ack_levels_are_explicit_and_never_claim_more_than_proven() {
        assert!(!DurabilityAckLevel::MemoryOnlyUnverified.is_process_crash_safe());
        assert!(!DurabilityAckLevel::MemoryOnlyUnverified.is_power_loss_verified());
        assert!(DurabilityAckLevel::ProcessCrashSafe.is_process_crash_safe());
        assert!(!DurabilityAckLevel::ProcessCrashSafe.is_power_loss_verified());
        assert!(DurabilityAckLevel::PowerLossVerified.is_process_crash_safe());
        assert!(DurabilityAckLevel::PowerLossVerified.is_power_loss_verified());
        assert!(DurabilityAckLevel::MemoryOnlyUnverified < DurabilityAckLevel::ProcessCrashSafe);
        assert!(DurabilityAckLevel::ProcessCrashSafe < DurabilityAckLevel::PowerLossVerified);
        assert_eq!(
            LocalRollbackBoundary::default(),
            LOCAL_ROLLBACK_BOUNDARY,
            "报告结构必须诚实带出本地抗回滚边界"
        );
    }

    #[test]
    fn protection_failure_is_fail_closed_and_never_overwrites_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut store = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(ToggleProtector::new(Arc::clone(&fail))),
        );
        let (_, state) = state_with_word(SENTINEL);
        store.save(&state).unwrap();
        let before = all_files(store.dir());

        fail.store(true, Ordering::Release);
        let report = store.load();
        assert_eq!(report.degraded, Some(DegradedReason::ProtectionUnavailable));
        assert!(report.state.events.is_empty());
        assert!(store.protection_failed());
        assert!(store.is_blocked());
        assert_eq!(
            store.save(&state),
            Err(StoreError::Protection),
            "保护失败后必须拒绝持久化"
        );
        assert_eq!(all_files(store.dir()), before, "旧库绝不能被空状态覆盖");
    }

    #[test]
    fn deleted_words_do_not_resurrect_through_the_authenticated_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x66);
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, SENTINEL));
        consolidator.step(MAX_STABLE_QUEUE);
        let with_word = consolidator.export_state();
        let backup = store.save(&with_word).unwrap();

        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: SENTINEL.to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        let deleted = consolidator.export_state();
        let primary = store.save(&deleted).unwrap();
        assert_ne!(backup.slot, primary.slot);

        // 主槽被截断 → 回退到仍含旧事实的备槽;墓碑仍必须否决已删词。
        let primary_path = store.dir().join(primary.slot.file_name());
        let mut truncated = fs::read(&primary_path).unwrap();
        truncated.truncate(truncated.len() - 1);
        fs::write(&primary_path, truncated).unwrap();

        let report = store.load();
        assert_eq!(report.recovery, Some(RecoveryReason::ActiveSlotCorrupt));
        let restored = Consolidator::restore(report.state);
        assert!(
            restored.snapshot().global().words("ni").is_empty(),
            "认证信封恢复不得复活已删除的词"
        );
        assert_no_plaintext(store.dir());
    }

    #[derive(Clone, Copy)]
    struct XorProtector(u8);

    impl PayloadProtector for XorProtector {
        fn seal(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            Ok(payload.iter().map(|byte| byte ^ self.0).collect())
        }

        fn open(&self, payload: &[u8]) -> Result<Vec<u8>, StoreError> {
            Ok(payload.iter().map(|byte| byte ^ self.0).collect())
        }
    }

    // ---- 1000 轮随机故障组合矩阵 ----

    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        fn next(&mut self) -> u64 {
            let mut state = self.0;
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.0 = state;
            state
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound.max(1)
        }
    }

    /// 额度/耐久专项 1,000 轮随机故障:额度耗尽、额度损坏、额度回滚、
    /// 目录刷写失败、锁内代漂移、缺墓碑、旧槽回放、提交各阶段断电。
    ///
    /// 每轮都先持久确认一次删除,再注入故障;断言 0 复活、0 坏库覆盖、
    /// 0 伪耐久 ACK、0 明文泄漏。
    #[test]
    fn budget_and_durability_fault_matrix_1000_rounds() {
        const ROUNDS: usize = 1000;
        const MODES: u64 = 12;
        let mut rng = Rng::new(0x16_b0d9_2026_1216);
        let mut seen = [0usize; MODES as usize];

        for round in 0..ROUNDS {
            let dir = tempfile::tempdir().unwrap();
            let key = (round as u8).wrapping_mul(17).wrapping_add(3);
            let mut store = sealed_store(&dir, key);
            store.set_nonce_budget_for_test(64);

            let mut consolidator = Consolidator::new();
            consolidator.enqueue_stable(word_event(1, "保留"));
            consolidator.enqueue_stable(word_event(2, "待删"));
            consolidator.step(MAX_STABLE_QUEUE);
            let first = consolidator.export_state();
            let first_save = store.save(&first).unwrap();
            let old_slot = fs::read(store.dir().join(first_save.slot.file_name())).unwrap();
            let old_budget = fs::read(store.dir().join(BUDGET_FILE)).unwrap();

            consolidator.enqueue_control(ControlCommand::DeleteWord {
                scope: lueying_memory::event::MemoryScope::Global,
                word: "待删".to_owned(),
            });
            consolidator.step(MAX_STABLE_QUEUE);
            store.save(&consolidator.export_state()).unwrap();

            consolidator.enqueue_stable(word_event(3, "新"));
            consolidator.step(MAX_STABLE_QUEUE);
            let third = consolidator.export_state();

            let mode = rng.below(MODES);
            seen[mode as usize] += 1;
            match mode {
                0 => {
                    // 额度损坏:删除 / 明文垃圾 / 翻转标签。
                    let path = store.dir().join(BUDGET_FILE);
                    match rng.below(3) {
                        0 => fs::remove_file(&path).unwrap(),
                        1 => fs::write(&path, b"broken budget").unwrap(),
                        _ => {
                            let mut bytes = fs::read(&path).unwrap();
                            let last = bytes.len() - 1;
                            bytes[last] ^= 0x80;
                            fs::write(&path, bytes).unwrap();
                        }
                    }
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(
                        report.degraded,
                        Some(DegradedReason::InvocationBudgetInvalid)
                    );
                    assert!(report.state.events.is_empty());
                    assert!(fresh.is_blocked());
                    assert!(fresh.save(&third).is_err());
                }
                1 => {
                    // 额度回滚:清单已到第 3 代,账本退回第 1 代。
                    store.save(&third).unwrap();
                    fs::write(store.dir().join(BUDGET_FILE), &old_budget).unwrap();
                    let fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(
                        report.degraded,
                        Some(DegradedReason::InvocationBudgetInvalid)
                    );
                    assert!(fresh.is_blocked());
                }
                2 => {
                    // 额度耗尽:把上限压到当前已预留值。
                    let current = store.read_budget(None, None).unwrap().unwrap();
                    rewrite_budget_for_test(
                        &store,
                        current.reserved,
                        current.committed_generation,
                        current.reserved,
                    );
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(
                        report.degraded,
                        Some(DegradedReason::InvocationBudgetExhausted)
                    );
                    assert!(fresh.is_blocked());
                    assert!(fresh.save(&third).is_err());
                }
                3 => {
                    // 目录刷写失败:预留在刷写步骤失败,绝不能返回 ACK。
                    store.set_test_fault(TestFault::DirectoryFlushFailure);
                    assert!(store.save(&third).is_err());
                    assert!(store.is_blocked());
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(report.degraded, None);
                    assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                    fresh.save(&third).unwrap();
                    assert_eq!(fresh.load().degraded, None);
                }
                4 => {
                    // 锁内代漂移:另一写者绕过锁推进清单,本进程必须拒绝 ACK。
                    store.set_test_fault(TestFault::DriftAfterBudgetReservation);
                    assert!(store.save(&third).is_err());
                    assert!(store.is_blocked());
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    if let Some(_reason) = report.degraded {
                        assert!(fresh.is_blocked());
                        assert!(report.state.events.is_empty());
                    } else {
                        assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                        let mut next = report.state.clone();
                        next.revision = report.revision.next();
                        fresh.save(&next).unwrap();
                    }
                }
                5 => {
                    // 缺墓碑:有库证据却没有删除基线,隔离且不补写。
                    fs::remove_file(store.dir().join(TOMBSTONES_FILE)).unwrap();
                    let fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(
                        report.degraded,
                        Some(DegradedReason::DeletionBaselineMissing)
                    );
                    assert!(!fresh.dir().join(TOMBSTONES_FILE).exists());
                    assert!(fresh.is_blocked());
                }
                6 => {
                    // 旧槽回放:把第 1 代槽密文搬进第 3 代主槽。
                    let third_save = store.save(&third).unwrap();
                    fs::write(store.dir().join(third_save.slot.file_name()), &old_slot).unwrap();
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    if report.degraded.is_some() {
                        assert!(fresh.is_blocked());
                        assert!(report.state.events.is_empty());
                    } else {
                        assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                        let mut next = report.state.clone();
                        next.revision = report.revision.next();
                        fresh.save(&next).unwrap();
                    }
                }
                7 => {
                    // 提交的四个阶段断电:额度预留后、墓碑后、快照后、清单后。
                    let fault = [
                        TestFault::StopAfterBudgetReservation,
                        TestFault::StopAfterTombstoneWrite,
                        TestFault::StopAfterSnapshotWrite,
                        TestFault::StopAfterManifestWrite,
                    ][rng.below(4) as usize];
                    store.set_test_fault(fault);
                    assert!(store.save(&third).is_err(), "{fault:?} 绝不能返回 ACK");
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    if report.degraded.is_some() {
                        assert!(fresh.is_blocked());
                        assert!(report.state.events.is_empty());
                    } else {
                        assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                        let mut next = report.state.clone();
                        next.revision = report.revision.next();
                        fresh.save(&next).unwrap();
                        let again = fresh.load();
                        assert_eq!(again.degraded, None);
                        assert!(!words(&again, "ni").iter().any(|word| word == "待删"));
                    }
                }
                8 => {
                    // 坏隔离标记:必须隔离,绝不当作无标记;删除后可恢复保存。
                    store.save(&third).unwrap();
                    store.write_isolation_marker_at(8).unwrap();
                    let marker = store.dir().join(ISOLATION_MARKER_FILE);
                    let mut marker_bytes = fs::read(&marker).unwrap();
                    let last = marker_bytes.len() - 1;
                    marker_bytes[last] ^= 0x80;
                    fs::write(&marker, marker_bytes).unwrap();
                    let fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(
                        report.degraded,
                        Some(DegradedReason::IsolationMarkerInvalid)
                    );
                    assert!(fresh.is_blocked());
                    assert!(report.state.events.is_empty());
                    fs::remove_file(&marker).unwrap();
                    let mut recovered = sealed_store(&dir, key);
                    let report = recovered.load();
                    assert_eq!(report.degraded, None);
                    assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                    let mut next = report.state.clone();
                    next.revision = report.revision.next();
                    recovered.save(&next).unwrap();
                    assert_eq!(recovered.load().degraded, None);
                }
                9 => {
                    // 末账失败:绝不返回 ACK;清单已切换时按清单恢复并再保存。
                    store.set_test_fault(TestFault::FinalLedgerFailure);
                    assert!(store.save(&third).is_err());
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    assert_eq!(report.degraded, None);
                    assert!(report.commit_generation >= 3);
                    assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                    let mut next = report.state.clone();
                    next.revision = report.revision.next();
                    fresh.save(&next).unwrap();
                    assert_eq!(fresh.load().degraded, None);
                }
                10 => {
                    // 三次正文封装的前/后硬停:都不得返回 ACK,也不得复活。
                    let fault = [
                        TestFault::StopBeforeTombstoneSeal,
                        TestFault::StopAfterTombstoneSeal,
                        TestFault::StopBeforeSnapshotSeal,
                        TestFault::StopAfterSnapshotSeal,
                        TestFault::StopBeforeManifestSeal,
                        TestFault::StopAfterManifestSeal,
                    ][rng.below(6) as usize];
                    store.set_test_fault(fault);
                    assert!(store.save(&third).is_err(), "{fault:?} 绝不能返回 ACK");
                    let mut fresh = sealed_store(&dir, key);
                    let report = fresh.load();
                    if report.degraded.is_some() {
                        assert!(fresh.is_blocked());
                        assert!(report.state.events.is_empty());
                    } else {
                        assert!(!words(&report, "ni").iter().any(|word| word == "待删"));
                        let mut next = report.state.clone();
                        next.revision = report.revision.next();
                        fresh.save(&next).unwrap();
                        let again = fresh.load();
                        assert_eq!(again.degraded, None);
                        assert!(!words(&again, "ni").iter().any(|word| word == "待删"));
                    }
                }
                _ => {
                    // 首次独立零账发布前/后硬停:无正文、可恢复、再保存。
                    let first_dir = tempfile::tempdir().unwrap();
                    let mut first_store = sealed_store(&first_dir, key);
                    let fault = if rng.below(2) == 0 {
                        TestFault::StopBeforeFirstLedgerPublication
                    } else {
                        TestFault::StopAfterFirstLedgerPublication
                    };
                    first_store.set_test_fault(fault);
                    assert!(first_store.save(&first).is_err());
                    assert!(!first_store.dir().join(METADATA_FILE).exists());
                    assert!(!first_store.dir().join(TOMBSTONES_FILE).exists());
                    assert!(!first_store.dir().join(SNAPSHOT_A_FILE).exists());
                    assert!(!first_store.dir().join(SNAPSHOT_B_FILE).exists());
                    let mut fresh = sealed_store(&first_dir, key);
                    assert_eq!(fresh.load().degraded, None);
                    fresh.save(&first).unwrap();
                    assert_no_plaintext(first_dir.path());
                }
            }
            assert_no_plaintext(dir.path());
        }

        assert!(
            seen.iter().all(|&count| count > 0),
            "1,000 轮必须覆盖全部专项故障模式: {seen:?}"
        );
        eprintln!("额度/耐久故障矩阵 1000 轮覆盖: {seen:?}");
    }

    /// 每轮随机叠加 1..=3 个故障,断言:
    ///
    /// * 任何降级都必须锁写、空状态、证据零改写;
    /// * 未降级时绝不复活已删除/已撤回的词;
    /// * 槽密文被回滚/挪槽/截断时绝不采纳旧代;
    /// * 目录里任何时刻都不出现明文标记。
    #[test]
    fn fault_matrix_1000_rounds() {
        const ROUNDS: usize = 1000;
        const FAULTS: u64 = 11;
        let mut rng = Rng::new(0x9f3a_c0de_2026_0917);
        let mut degraded_rounds = 0usize;
        let mut recovered_rounds = 0usize;
        let mut clean_rounds = 0usize;
        let mut rollback_rounds = 0usize;

        for round in 0..ROUNDS {
            let dir = tempfile::tempdir().unwrap();
            let key = (round as u8).wrapping_mul(31).wrapping_add(7);
            let mut store = sealed_store(&dir, key);

            let mut consolidator = Consolidator::new();
            consolidator.enqueue_stable(word_event(1, &format!("{SENTINEL}-a-{round}")));
            consolidator.enqueue_stable(word_event(2, &format!("{SENTINEL}-b-{round}")));
            consolidator.enqueue_stable(word_event(3, &format!("{SENTINEL}-c-{round}")));
            consolidator.step(MAX_STABLE_QUEUE);
            let first = consolidator.export_state();
            let first_save = store.save(&first).unwrap();
            let gen1_files = all_files(store.dir());
            let old_slot_bytes = fs::read(store.dir().join(first_save.slot.file_name())).unwrap();
            let old_manifest = fs::read(store.dir().join(METADATA_FILE)).unwrap();
            let old_tombstones = fs::read(store.dir().join(TOMBSTONES_FILE)).unwrap();

            consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(1) });
            consolidator.enqueue_control(ControlCommand::DeleteWord {
                scope: lueying_memory::event::MemoryScope::Global,
                word: format!("{SENTINEL}-b-{round}"),
            });
            consolidator.step(MAX_STABLE_QUEUE);
            let second = consolidator.export_state();
            let second_save = store.save(&second).unwrap();
            let active_path = store.dir().join(second_save.slot.file_name());
            let standby_path = store.dir().join(first_save.slot.file_name());

            let count = 1 + rng.below(3);
            let mut kinds = Vec::new();
            for _ in 0..count {
                let kind = rng.below(FAULTS);
                kinds.push(kind);
                match kind {
                    0 => {
                        // 翻主槽 1 字节。
                        if let Ok(mut bytes) = fs::read(&active_path) {
                            let at = rng.below(bytes.len() as u64) as usize;
                            bytes[at] ^= 0x01;
                            fs::write(&active_path, bytes).unwrap();
                        }
                    }
                    1 => {
                        // 截断主槽。
                        if let Ok(mut bytes) = fs::read(&active_path) {
                            let cut = 1 + rng.below(bytes.len().max(2) as u64 - 1) as usize;
                            bytes.truncate(bytes.len().saturating_sub(cut).max(1));
                            fs::write(&active_path, bytes).unwrap();
                        }
                    }
                    2 => {
                        let _ = fs::remove_file(&active_path);
                    }
                    3 => {
                        // 损坏备槽。
                        if let Ok(mut bytes) = fs::read(&standby_path) {
                            let at = rng.below(bytes.len() as u64) as usize;
                            bytes[at] ^= 0x80;
                            fs::write(&standby_path, bytes).unwrap();
                        }
                    }
                    4 => {
                        let _ = fs::remove_file(store.dir().join(TOMBSTONES_FILE));
                    }
                    5 => {
                        if let Ok(mut bytes) = fs::read(store.dir().join(TOMBSTONES_FILE)) {
                            let at = rng.below(bytes.len() as u64) as usize;
                            bytes[at] ^= 0x40;
                            fs::write(store.dir().join(TOMBSTONES_FILE), bytes).unwrap();
                        }
                    }
                    6 => {
                        if let Ok(mut bytes) = fs::read(store.dir().join(METADATA_FILE)) {
                            match rng.below(3) {
                                0 => {
                                    let at = rng.below(bytes.len() as u64) as usize;
                                    bytes[at] ^= 0x04;
                                    fs::write(store.dir().join(METADATA_FILE), bytes).unwrap();
                                }
                                1 => {
                                    bytes.truncate(bytes.len() / 2);
                                    fs::write(store.dir().join(METADATA_FILE), bytes).unwrap();
                                }
                                _ => {
                                    let _ = fs::remove_file(store.dir().join(METADATA_FILE));
                                }
                            }
                        }
                    }
                    7 => {
                        // 跨槽重放:旧槽密文搬进主槽。
                        fs::write(&active_path, &old_slot_bytes).unwrap();
                    }
                    8 => {
                        // 清单回滚到旧副本。
                        fs::write(store.dir().join(METADATA_FILE), &old_manifest).unwrap();
                    }
                    9 => {
                        // 墓碑回滚到删除前的副本。
                        fs::write(store.dir().join(TOMBSTONES_FILE), &old_tombstones).unwrap();
                    }
                    _ => {}
                }
            }

            assert_no_plaintext(store.dir());
            let before = all_files(store.dir());
            let report = store.load();
            let deleted_a = format!("{SENTINEL}-a-{round}");
            let deleted_b = format!("{SENTINEL}-b-{round}");
            let survivor = format!("{SENTINEL}-c-{round}");

            // 规格声明的边界:把 manifest + 墓碑 + 新槽一起还原成**完全一致**
            // 的旧提交,等价于整目录离线镜像回滚。没有目录外可信单调锚就无法
            // 与「库本来停在这一代」区分。这里不虚报已防御,只断言它最多回到
            // 真实提交过的旧视图,绝不出现从未提交过的内容。
            if before == gen1_files {
                rollback_rounds += 1;
                assert_eq!(report.degraded, None, "round {round} 陈旧回滚不应损坏");
                let visible = words(&report, "ni");
                for word in &visible {
                    assert!(
                        word == &deleted_a || word == &deleted_b || word == &survivor,
                        "round {round} 一致回滚暴露了从未提交的内容 {word}"
                    );
                }
                continue;
            }

            match report.degraded {
                Some(_) => {
                    degraded_rounds += 1;
                    assert!(
                        report.state.events.is_empty(),
                        "round {round} 降级却暴露了事件: {:?}",
                        kinds
                    );
                    assert!(
                        report.slot.is_none(),
                        "round {round} 降级却报告了槽位: {:?}",
                        kinds
                    );
                    assert!(store.is_blocked(), "round {round} 降级必须锁写");
                    assert!(store.save(&second).is_err(), "round {round} 降级后仍能写盘");
                    assert_eq!(
                        all_files(store.dir()),
                        before,
                        "round {round} 降级后改写了证据: {:?}",
                        kinds
                    );
                }
                None => {
                    let visible = words(&report, "ni");
                    assert!(
                        !visible.contains(&deleted_a),
                        "round {round} 复活了已撤回的提交: {:?}",
                        kinds
                    );
                    assert!(
                        !visible.contains(&deleted_b),
                        "round {round} 复活了已删除的词: {:?}",
                        kinds
                    );
                    for word in &visible {
                        assert!(
                            word == &survivor,
                            "round {round} 暴露了未知词 {word}: {:?}",
                            kinds
                        );
                    }
                    if report.recovery == Some(RecoveryReason::ActiveSlotCorrupt) {
                        recovered_rounds += 1;
                        assert_ne!(report.slot, Some(second_save.slot));
                    } else {
                        clean_rounds += 1;
                    }
                    // 未降级时后续提交必须仍可用且不复活。
                    let mut next = report.state.clone();
                    next.revision = report.revision.next();
                    let loaded_slot = report.slot.expect("未降级必须报告槽位");
                    let saved = store.save(&next).expect("未降级时必须仍可提交");
                    assert_eq!(
                        saved.slot,
                        loaded_slot.other(),
                        "round {round} 恢复后的提交必须写非当前槽"
                    );
                    let again = store.load();
                    assert_eq!(again.degraded, None);
                    let visible = words(&again, "ni");
                    assert!(!visible.contains(&deleted_a));
                    assert!(!visible.contains(&deleted_b));
                }
            }
        }

        assert_eq!(
            degraded_rounds + clean_rounds + recovered_rounds + rollback_rounds,
            ROUNDS,
            "故障矩阵必须覆盖全部轮次"
        );
        assert!(degraded_rounds > 0, "随机矩阵必须触发隔离路径");
        assert!(clean_rounds > 0, "随机矩阵必须有无损路径");
        assert!(recovered_rounds > 0, "随机矩阵必须触发单槽回退");
        eprintln!(
            "故障矩阵 1000 轮: 隔离 {degraded_rounds} / 回退 {recovered_rounds} / 完好 {clean_rounds} / 整库一致回滚(已声明边界) {rollback_rounds}"
        );
    }

    #[test]
    fn commit_interrupted_before_manifest_switch_is_recovered_without_resurrection() {
        // 提交顺序是「墓碑 → 快照 → 清单」。断电发生在清单切换之前时,磁盘上
        // 的墓碑比清单新;删除只增不减,所以更新的认证墓碑必须被采纳。
        let dir = tempfile::tempdir().unwrap();
        let mut store = sealed_store(&dir, 0x52);
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, "保留"));
        consolidator.enqueue_stable(word_event(2, "待删"));
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();
        let manifest_generation_1 = fs::read(store.dir().join(METADATA_FILE)).unwrap();

        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: "待删".to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();
        // 清单与额度账本水位退回切换前:墓碑与快照已经是第 2 代。
        fs::write(store.dir().join(METADATA_FILE), &manifest_generation_1).unwrap();
        let current_budget = store.read_budget(None, None).unwrap().unwrap();
        rewrite_budget_for_test(
            &store,
            current_budget.reserved,
            /* committed_generation */ 1,
            current_budget.limit,
        );

        let mut recovered = sealed_store(&dir, 0x52);
        let report = recovered.load();
        assert_eq!(report.degraded, None, "更新的认证墓碑必须被采纳");
        let restored = Consolidator::restore(report.state.clone());
        let visible: Vec<String> = restored
            .snapshot()
            .global()
            .words("ni")
            .iter()
            .map(|word| word.word.clone())
            .collect();
        assert_eq!(visible, vec!["保留".to_owned()], "更新的墓碑必须否决已删词");

        // 采纳之后仍能继续提交,并把删除基线写回清单。
        let mut next = report.state.clone();
        next.revision = report.revision.next();
        recovered.save(&next).unwrap();
        assert_eq!(recovered.load().degraded, None);
    }

    #[test]
    fn save_refuses_when_the_deletion_baseline_moved_underneath() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = sealed_store(&dir, 0x53);
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, "保留"));
        consolidator.enqueue_stable(word_event(2, "待删"));
        consolidator.step(MAX_STABLE_QUEUE);
        first.save(&consolidator.export_state()).unwrap();
        let manifest_generation_1 = fs::read(first.dir().join(METADATA_FILE)).unwrap();
        let budget_before_second = fs::read(first.dir().join(BUDGET_FILE)).unwrap();
        assert_eq!(first.load().degraded, None);

        // 另一会话完成了一次「墓碑已落盘、清单尚未切换」的提交。
        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: "待删".to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        let mut second = sealed_store(&dir, 0x53);
        second.load();
        second.save(&consolidator.export_state()).unwrap();
        fs::write(first.dir().join(METADATA_FILE), &manifest_generation_1).unwrap();
        fs::write(first.dir().join(BUDGET_FILE), &budget_before_second).unwrap();

        // 第一会话的删除基线已经过期:绝不能写出更旧的墓碑让已删词复活。
        assert_eq!(
            first.save(&consolidator.export_state()),
            Err(StoreError::Disabled),
            "删除基线被推进后必须拒绝陈旧写入"
        );
        assert!(first.is_blocked());
    }

    #[test]
    fn full_directory_rollback_is_a_declared_boundary() {
        // 整目录(= manifest + 墓碑 + 双槽 + 密钥)一致回滚到更早的提交,在
        // 没有目录外可信单调锚时无法与「库本来停在这一代」区分。规格要求
        // 诚实声明边界,而不是虚构已防御整盘快照回滚。
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let (mut consolidator, first) = state_with_word(SENTINEL);
        store.save(&first).unwrap();
        let gen1 = all_files(store.dir());

        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: lueying_memory::event::MemoryScope::Global,
            word: SENTINEL.to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();
        assert!(store.load().degraded.is_none());

        // 恢复整目录旧镜像:先删掉旧镜像里没有的文件,再逐文件覆盖。
        for (path, _) in all_files(store.dir()) {
            if !gen1.iter().any(|(old, _)| old == &path) {
                fs::remove_file(&path).unwrap();
            }
        }
        for (path, bytes) in &gen1 {
            fs::write(path, bytes).unwrap();
        }

        let report = store_in(&dir).load();
        assert_eq!(
            report.degraded, None,
            "整目录一致回滚没有目录外锚,不可能被本文检测"
        );
        // 撤回记录随整目录一起消失:这是已声明的边界,不是静默降级。
        assert!(
            Consolidator::restore(report.state).tombstones().is_empty(),
            "回滚后的视图正是当年真实提交过的旧视图"
        );
        // 声明必须在模块文档与交付报告里,不能只写在测试注释里。
        let source = include_str!("memory_store.rs");
        assert!(
            source.contains("没有目录外可信单调锚"),
            "必须诚实声明整盘快照回滚边界"
        );
    }

    // ---- 仅 Windows 真机运行:DPAPI + CNG AES-256-GCM ----
    //
    // 本宿主机是 Linux,下面三个测试只做 Windows 交叉编译核验;真正的
    // `CryptProtectData` / `BCryptEncrypt` / `SetNamedSecurityInfoW` 往返必须
    // 在 Windows CI 或实机上跑一次。它们同时是 Windows 侧 fail-closed 行为的
    // 验收用例。

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_aes_gcm_round_trips_in_a_fresh_process_instance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory");
        let (_, state) = state_with_word(SENTINEL);
        let saved = {
            let mut store = MemoryStore::new(path.clone());
            let saved = store.save(&state).unwrap();
            assert!(
                store.dir().join(KEY_FILE).is_file(),
                "Windows 生产路径必须落地 DPAPI 封装的主密钥"
            );
            assert_no_plaintext(store.dir());
            drop(store);
            saved
        };

        // 全新实例:没有 OnceLock 命中,必须真正重新 DPAPI 解包并跑自检。
        let mut fresh = MemoryStore::new(path.clone());
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.revision, saved.revision);
        assert_eq!(report.slot, Some(saved.slot));
        let restored = Consolidator::restore(report.state);
        assert_eq!(restored.snapshot().global().words("ni")[0].word, SENTINEL);

        // 再提交一次,确认新实例能继续推进代次。
        let mut next = state.clone();
        next.revision = saved.revision.next();
        fresh.save(&next).unwrap();
        assert_eq!(fresh.commit_generation(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn windows_missing_key_fails_closed_without_regenerating_or_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory");
        let (_, state) = state_with_word(SENTINEL);
        {
            let mut store = MemoryStore::new(path.clone());
            store.save(&state).unwrap();
        }
        let before: Vec<(PathBuf, Vec<u8>)> = all_files(&path);
        assert!(path.join(KEY_FILE).is_file());

        // 删掉密钥后换一个全新存储句柄:绝不能用新密钥覆盖旧库。
        fs::remove_file(path.join(KEY_FILE)).unwrap();
        let mut fresh = MemoryStore::new(path.clone());
        let report = fresh.load();
        assert_eq!(report.degraded, Some(DegradedReason::ProtectionUnavailable));
        assert!(report.state.events.is_empty());
        assert!(!path.join(KEY_FILE).exists(), "缺失密钥时绝不自动重建");
        assert!(fresh.is_blocked());
        assert_eq!(fresh.save(&state), Err(StoreError::Protection));
        let after: Vec<(PathBuf, Vec<u8>)> = all_files(&path);
        assert_eq!(after.len(), before.len() - 1, "旧库证据绝不能被覆盖或清空");
        for (path, bytes) in &after {
            if path.file_name().and_then(|name| name.to_str()) == Some(KEY_FILE) {
                panic!("缺失密钥时绝不重建");
            }
            let original = before
                .iter()
                .find(|(before_path, _)| before_path == path)
                .map(|(_, bytes)| bytes);
            assert_eq!(original, Some(bytes), "旧库文件被改写: {}", path.display());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_tampered_key_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory");
        let (_, state) = state_with_word(SENTINEL);
        {
            let mut store = MemoryStore::new(path.clone());
            store.save(&state).unwrap();
        }
        let key_path = path.join(KEY_FILE);
        let mut bytes = fs::read(&key_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&key_path, bytes).unwrap();

        let fresh = MemoryStore::new(path.clone());
        let report = fresh.load();
        assert_eq!(report.degraded, Some(DegradedReason::ProtectionUnavailable));
        assert!(fresh.is_blocked());
    }

    // ---- 阶段 0 §8.1 三处缺陷的回归用例 ----
    //
    // 旧实现对应用法:目录不存在被 `load_existing` 当 I/O 故障 → 首启锁存
    // 禁写;`CngAesGcm` 在生成密钥前 drop 掉 provider → AES-GCM 整体不可用;
    // `INHERIT_CHILDREN = 0x02|0x04` → 受保护目录的 DACL 核验恒失败。

    #[cfg(windows)]
    #[test]
    fn windows_first_load_in_an_absent_directory_is_not_a_protection_failure() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory");
        assert!(!path.exists(), "前置条件:memory 目录必须尚不存在");

        let (_, state) = state_with_word(SENTINEL);
        let mut store = MemoryStore::new(path.clone());
        let report = store.load();
        assert_eq!(report.degraded, None, "目录不存在只是首次无键,不是保护失败");
        assert!(!store.protection_failed());
        assert!(!store.is_blocked(), "首启的 load() 绝不允许锁存禁写");

        // 旧实现到这里就返回 StoreError::Protection,并永久禁写。
        let saved = store.save(&state).expect("全新安装的首次保存必须成功");
        assert!(path.join(KEY_FILE).is_file(), "首次保存必须落地主密钥");
        let first_generation = store.commit_generation();
        drop(store);

        // 重启必须读回同一份证据,而不是一个新库。
        let mut fresh = MemoryStore::new(path.clone());
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.revision, saved.revision);
        assert_eq!(report.slot, Some(saved.slot));
        assert_eq!(report.commit_generation, first_generation);
        let restored = Consolidator::restore(report.state);
        assert_eq!(restored.snapshot().global().words("ni")[0].word, SENTINEL);
    }

    #[cfg(windows)]
    #[test]
    fn windows_cng_aead_round_trips_and_releases_the_provider_on_drop() {
        // 每次循环都新建 provider + 对称密钥,再整实例析构:旧实现第一步
        // (BCryptGenerateSymmetricKey 用已关闭的 provider)就失败。
        let secret = [0x5au8; KEY_LEN];
        for _ in 0..4 {
            dpapi::cng_round_trip(&secret).expect("AES-256-GCM 往返与句柄析构必须无异常");
        }

        // 真实存储路径:一次性 CNG 句柄的 DPAPI + AES-GCM 组合必须反复可用。
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory");
        let (_, state) = state_with_word(SENTINEL);
        let mut store = MemoryStore::new(path.clone());
        let first = store.save(&state).unwrap();
        let mut next = state.clone();
        next.revision = first.revision.next();
        store.save(&next).unwrap();
        drop(store);

        let mut fresh = MemoryStore::new(path.clone());
        let report = fresh.load();
        assert_eq!(report.degraded, None);
        assert_eq!(report.revision, next.revision);
        let restored = Consolidator::restore(report.state);
        assert_eq!(restored.snapshot().global().words("ni")[0].word, SENTINEL);
    }

    #[cfg(windows)]
    #[test]
    fn windows_protected_directory_and_new_files_keep_object_and_container_inherit_aces() {
        /// `OBJECT_INHERIT_ACE`:子文件继承。
        const OBJECT_INHERIT: u8 = 0x01;
        /// `CONTAINER_INHERIT_ACE`:子目录继承。
        const CONTAINER_INHERIT: u8 = 0x02;
        /// `NO_PROPAGATE_INHERIT_ACE`:会让子对象只剩一层,必须不出现。
        const NO_PROPAGATE: u8 = 0x04;
        const BOTH: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory");

        // 旧常量 0x06 下,这一行内部核验(0x03 & 0x06 = 0x02 ≠ 0x06)必然失败。
        sys::ensure_dir(&path).expect("受保护目录必须能通过自己的 DACL 核验");

        let entries = sys::ace_summary(&path).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "只允许用户与 SYSTEM 两个主体: {entries:?}"
        );
        assert!(
            entries.iter().any(|(_, sid)| sid == "S-1-5-18"),
            "SYSTEM 必须在允许清单里: {entries:?}"
        );
        for (flags, sid) in &entries {
            assert_eq!(
                *flags & BOTH,
                BOTH,
                "目录 ACE 必须同时带 OBJECT_INHERIT 0x01 与 CONTAINER_INHERIT 0x02 (sid {sid})"
            );
            assert_eq!(
                *flags & NO_PROPAGATE,
                0,
                "目录 ACE 不得带 NO_PROPAGATE_INHERIT 0x04 (sid {sid})"
            );
        }

        // 新建文件走显式 file_sddl(无继承位):继承位绝不能漏到文件上。
        let key = path.join(KEY_FILE);
        let created = sys::create_new_file(&key, b"stage0-0b");
        assert!(
            matches!(created, Ok(CreateOutcome::Created)),
            "新建受保护文件必须成功"
        );
        let file_entries = sys::ace_summary(&key).unwrap();
        assert_eq!(
            file_entries.len(),
            2,
            "文件只允许用户与 SYSTEM: {file_entries:?}"
        );
        for (flags, sid) in &file_entries {
            assert_eq!(*flags & BOTH, 0, "文件 ACE 不得带继承位 (sid {sid})");
        }

        // 子目录必须由父目录继承到两个继承位,并且仍然只有这两个主体。
        let child = path.join("child");
        std::fs::create_dir(&child).unwrap();
        let child_entries = sys::ace_summary(&child).unwrap();
        assert_eq!(
            child_entries.len(),
            2,
            "子目录只应继承用户与 SYSTEM: {child_entries:?}"
        );
        for (flags, sid) in &child_entries {
            assert_eq!(
                *flags & BOTH,
                BOTH,
                "子目录必须继承 OBJECT|CONTAINER 继承位 (sid {sid})"
            );
        }
    }
}

#[cfg(any(test, windows))]
#[path = "v1_disk.rs"]
pub(crate) mod v1_disk;
