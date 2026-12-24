//! V1 个人库的认证信封、DPAPI 密钥、文件锁与原子写入。
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
/// 快照 A 文件名。
pub const SNAPSHOT_A_FILE: &str = "snapshot.A";
/// 快照 B 文件名。
pub const SNAPSHOT_B_FILE: &str = "snapshot.B";
/// Windows 主密钥文件名(DPAPI 封装)。
pub const KEY_FILE: &str = "memory.key.dpapi";
/// 跨会话排他写锁文件名。文件本身为空,只承载 OS 文件锁。
pub const LOCK_FILE: &str = "memory.lock";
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

use crate::v1_profile::DurabilityAckLevel;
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
/// Windows 使用 [`DpapiProtector`]，测试可注入独立的保护器。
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
    let tag = lueying_core::v1::calibration::sha(&out);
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
    let expected_tag = lueying_core::v1::calibration::sha(&payload[..tag_start]);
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
        (wanted - min).is_multiple_of(increment)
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

pub(crate) struct MemoryStore {
    dir: PathBuf,
    protector: Box<dyn PayloadProtector>,
}
impl MemoryStore {
    #[cfg(windows)]
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self {
            protector: Box::new(DpapiProtector::new(dir.clone())),
            dir,
        }
    }
    #[cfg(test)]
    pub(crate) fn with_protector(
        dir: impl Into<PathBuf>,
        protector: Box<dyn PayloadProtector>,
    ) -> Self {
        Self {
            dir: dir.into(),
            protector,
        }
    }
}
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
                Ok(())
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{AeadCipher, ENVELOPE_NONCE_LEN, ENVELOPE_TAG_LEN, EnvelopeProtector, StoreError};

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
}
#[path = "v1_disk.rs"]
pub(crate) mod v1_disk;

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    #[test]
    fn windows_cng_aead_round_trips_and_releases_the_provider_on_drop() {
        // 每次循环都新建 provider + 对称密钥,再整实例析构:旧实现第一步
        // (BCryptGenerateSymmetricKey 用已关闭的 provider)就失败。
        let secret = [0x5au8; KEY_LEN];
        for _ in 0..4 {
            dpapi::cng_round_trip(&secret).expect("AES-256-GCM 往返与句柄析构必须无异常");
        }
    }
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
