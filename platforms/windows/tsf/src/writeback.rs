//! 写回证明归集、统一封页代与提交三态账本。
//!
//! 这一层是纯状态机,不依赖 Win32,Linux 上可以直接单测。它回答三个问题:
//!
//! * 一份应答页与上一份是不是同一封页代(首个键回包与轮询 `Sync` 共用);
//! * 一批提交现在处于 `Pending → Applied / FailedRetryable / RejectedStale`
//!   的哪一态,是否允许写文档、是否已经确认真实写回;
//! * 写回证明能安全异步发送多少、何时必须丢弃并标记「不学」。
//!
//! 编辑会话只在内存里记录结果;真正的 `CommitAck` 由调用方离开编辑锁后经
//! [`crate::client::Client`] 的有界异步队列发送,禁止在 TSF 编辑锁内同步往返
//! Server。写回前绝不 `remember`,只有编辑会话真正完成写回才晋升 `Applied`。
//!
//! 规格 4.8 的铁律:
//!
//! * 正文 `SetText` 成功后,后续 preedit 更新失败不得把正文标成 `Failed`;
//! * `SetText` 成功但 `EndComposition` 失败标为 `EndCompositionFailed`;
//! * 部分写入或范围不确定标为 `Ambiguous`;
//! * 每个能精确映射的 `commit_id` 恰好产出一条确认。

use std::collections::VecDeque;

use lueying_protocol::{
    CommitAckBatch, CommitBatchMeta, CommitPart, Reply, WireCommitId, WireWriteProof,
};

/// 一次编辑会话实际走到了哪一步。只描述物理写回,不携带任何正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteExecution {
    /// 正文与后续内联文本都写入成功。
    Complete,
    /// 正文写入成功,但随后的 preedit 更新失败;正文仍然是已写入。
    BodyAppliedPreeditFailed,
    /// 正文写入成功,但 `EndComposition` 失败;暂不晋升学习。
    EndCompositionFailed,
    /// 同批整体成功,但只有前 `exact` 个片段能精确映射。
    /// 当前物理写入是整段拼接,保留这个状态供映射不完整时使用。
    #[allow(dead_code)]
    AppliedPartial { exact: usize },
    /// 正文写入失败。
    Failed,
    /// 编辑会话被取消或上下文已断开。
    Cancelled,
    /// 实际写入范围不确定,或文本可能被宿主改写。
    Ambiguous,
    /// 旧上下文或过期 guard,证明失效。
    Stale,
}

impl WriteExecution {
    /// 单个片段对应的证明。`exact` 只用于 `AppliedPartial` 的精确映射范围。
    pub(crate) fn proof(self, index: usize) -> WireWriteProof {
        match self {
            Self::Complete | Self::BodyAppliedPreeditFailed => WireWriteProof::Applied,
            Self::EndCompositionFailed => WireWriteProof::EndCompositionFailed,
            Self::AppliedPartial { exact } => {
                if index < exact {
                    WireWriteProof::AppliedPartial
                } else {
                    WireWriteProof::Ambiguous
                }
            }
            Self::Failed => WireWriteProof::Failed,
            Self::Cancelled => WireWriteProof::Cancelled,
            Self::Ambiguous => WireWriteProof::Ambiguous,
            Self::Stale => WireWriteProof::Stale,
        }
    }
}

/// 生成一批写回证明。没有批次身份或没有可确认片段时返回 `None`。
///
/// 未分配身份的片段(没有对应学习意图)直接跳过;重复的 `commit_id` 只保留
/// 第一次,保证每个提交恰好确认一次。
pub(crate) fn ack_batch(
    meta: Option<CommitBatchMeta>,
    parts: &[CommitPart],
    execution: WriteExecution,
) -> Option<CommitAckBatch> {
    let meta = meta?;
    let mut outcomes = Vec::with_capacity(parts.len());
    let mut seen = Vec::with_capacity(parts.len());
    let mut index = 0;
    for part in parts {
        if !part.commit_id.is_assigned() {
            continue;
        }
        if seen.contains(&part.commit_id) {
            continue;
        }
        seen.push(part.commit_id);
        outcomes.push((part.commit_id, execution.proof(index)));
        index += 1;
    }
    if outcomes.is_empty() {
        return None;
    }
    Some(CommitAckBatch {
        session: meta.session,
        incarnation: meta.incarnation,
        focus_epoch: meta.focus_epoch,
        batch_id: meta.batch_id,
        outcomes,
    })
}

/// 一份应答里可确认的片段数(只用于零正文日志)。
pub(crate) fn assigned_count(parts: &[CommitPart]) -> usize {
    parts
        .iter()
        .filter(|part| part.commit_id.is_assigned())
        .count()
}

/// 一批提交的幂等键。顺序与身份都取自 Server 签发的批次号。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BatchKey {
    pub(crate) session: u64,
    pub(crate) incarnation: u64,
    pub(crate) focus_epoch: u64,
    pub(crate) batch_id: u64,
}

impl From<CommitBatchMeta> for BatchKey {
    fn from(meta: CommitBatchMeta) -> Self {
        Self {
            session: meta.session,
            incarnation: meta.incarnation,
            focus_epoch: meta.focus_epoch,
            batch_id: meta.batch_id,
        }
    }
}

impl From<CommitAckBatch> for BatchKey {
    fn from(batch: CommitAckBatch) -> Self {
        Self {
            session: batch.session,
            incarnation: batch.incarnation,
            focus_epoch: batch.focus_epoch,
            batch_id: batch.batch_id,
        }
    }
}

// ---------------------------------------------------------------------------
// 有界异步 ACK 队列
// ---------------------------------------------------------------------------

/// 队列容量:一次停顿/上屏最多攒几批。满即丢最老的一批并标记「不学」,
/// 绝不为了等 Server 把按键线程拖住。
pub(crate) const ACK_QUEUE_CAPACITY: usize = 16;

/// 一批 ACK 从离开编辑会话到真正写进管道的最大存活时间。过期即未证实,
/// 安全丢弃并标记「不学」;迟到 ACK 不能让旧文档重新获得学习资格。
pub(crate) const ACK_FRESH_MS: u64 = 4_000;

/// 一次普通请求最多附带几批 ACK。附带发送不加往返,但要在同一硬截止内
/// 读完对应应答,所以有上限。
#[cfg(test)]
pub(crate) const MAX_PIGGYBACK_ACKS: usize = 8;

#[derive(Clone, Debug)]
struct QueuedAck {
    batch: CommitAckBatch,
    enqueued_ms: u64,
}

/// 一次入队的结果。`evicted` 是队满时被顶掉、因此「不学」的批次数。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AckEnqueue {
    pub(crate) queued: bool,
    pub(crate) duplicate: bool,
    pub(crate) evicted: usize,
}

/// 有界有序 ACK 队列。只做内存移动,不碰管道。
#[derive(Debug)]
pub(crate) struct AckQueue {
    entries: VecDeque<QueuedAck>,
    capacity: usize,
    dropped: u64,
    duplicates: u64,
}

impl AckQueue {
    pub(crate) const fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: if capacity == 0 { 1 } else { capacity },
            dropped: 0,
            duplicates: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// 因队满或过期而没有送出的批次数;这些批次一律按「不学」处理。
    pub(crate) fn dropped_total(&self) -> u64 {
        self.dropped
    }

    #[cfg(test)]
    pub(crate) fn duplicate_total(&self) -> u64 {
        self.duplicates
    }

    /// 入队。队满时顶掉最老的一批并记一次「不学」;同一批次重复入队只记一次。
    pub(crate) fn enqueue(&mut self, batch: CommitAckBatch, now_ms: u64) -> AckEnqueue {
        let key = BatchKey::from(batch.clone());
        if self
            .entries
            .iter()
            .any(|entry| BatchKey::from(entry.batch.clone()) == key)
        {
            self.duplicates = self.duplicates.saturating_add(1);
            return AckEnqueue {
                queued: false,
                duplicate: true,
                evicted: 0,
            };
        }
        let mut evicted = 0;
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
            evicted += 1;
        }
        self.entries.push_back(QueuedAck {
            batch,
            enqueued_ms: now_ms,
        });
        AckEnqueue {
            queued: true,
            duplicate: false,
            evicted,
        }
    }

    /// 取最多 `max` 批仍在新鲜期内的 ACK;过期的直接丢弃并记「不学」。
    /// 顺序保持不变(队首到队尾)。
    pub(crate) fn take_fresh(
        &mut self,
        now_ms: u64,
        fresh_ms: u64,
        max: usize,
    ) -> Vec<CommitAckBatch> {
        let mut taken = Vec::new();
        while taken.len() < max {
            let Some(entry) = self.entries.front() else {
                break;
            };
            if now_ms.saturating_sub(entry.enqueued_ms) > fresh_ms {
                self.entries.pop_front();
                self.dropped = self.dropped.saturating_add(1);
                continue;
            }
            let entry = self.entries.pop_front().expect("队首刚检查过");
            taken.push(entry.batch);
        }
        taken
    }

    /// 断线时清空:这些批次都没有得到确认,全部按「不学」处理。
    #[cfg(test)]
    pub(crate) fn clear(&mut self) -> u64 {
        let dropped = self.entries.len() as u64;
        self.entries.clear();
        self.dropped = self.dropped.saturating_add(dropped);
        dropped
    }
}

impl Default for AckQueue {
    fn default() -> Self {
        Self::new(ACK_QUEUE_CAPACITY)
    }
}

// ---------------------------------------------------------------------------
// 统一封页代:首个键回包与轮询 Sync 共用
// ---------------------------------------------------------------------------

/// 内容摘要:两个独立 64 位 FNV 变体。只用于身份比较,不保留正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ContentDigest {
    first: u64,
    second: u64,
}

impl ContentDigest {
    const FIRST_SEED: u64 = 0xCBF2_9CE4_8422_2325;
    const SECOND_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
    const PRIME: u64 = 0x0000_0100_0000_01B3;
    const PRIME_TWO: u64 = 0xBF58_476D_1CE4_E5B9;

    fn new(seed: u8) -> Self {
        Self {
            first: Self::FIRST_SEED ^ u64::from(seed),
            second: Self::SECOND_SEED ^ (u64::from(seed) << 32),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.first ^= u64::from(byte);
            self.first = self.first.wrapping_mul(Self::PRIME);
            self.second ^= u64::from(byte).wrapping_add(0x9E37);
            self.second = self.second.wrapping_mul(Self::PRIME_TWO);
        }
    }

    /// 分隔符:避免 ["ab","c"] 与 ["a","bc"] 同摘要。
    fn separator(&mut self) {
        self.push(&[0xFF, 0x00, 0xFE]);
    }
}

/// 片段身份:身份号 + 序号 + UTF-16 跨度 + 文本摘要。
/// 相同文字不同消费(切片不同、序号不同、批次不同)在这里必然不同。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PartIdentity {
    pub(crate) instance: u64,
    pub(crate) counter: u64,
    pub(crate) ordinal: u32,
    pub(crate) utf16_len: u32,
    pub(crate) text: ContentDigest,
}

/// 这一页的动作类型。`Commit` 与 `CommitAndPreedit` 的消费跨度不同,
/// 即使文字完全一样也不能互相去重。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PageAction {
    /// 没有提交也没有内联文本(纯模式/空页)。
    Idle,
    /// 只有内联文本。
    Preedit,
    /// 只上屏(收组句)。
    Commit,
    /// 上屏后继续组句。
    CommitAndPreedit,
}

impl PageAction {
    fn of(reply: &Reply) -> Self {
        match (!reply.commits.is_empty(), !reply.preedit.is_empty()) {
            (true, true) => Self::CommitAndPreedit,
            (true, false) => Self::Commit,
            (false, true) => Self::Preedit,
            (false, false) => Self::Idle,
        }
    }
}

/// 一页的完整身份:服务器页号/revision + 动作版本 + 文本/消费跨度/动作类型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PageIdentity {
    pub(crate) session: u64,
    pub(crate) incarnation: u64,
    pub(crate) client_id: u32,
    /// 本地输入代次(按键/焦点/写回推进)。
    pub(crate) input_revision: u64,
    /// 服务器签发的发布版本。
    pub(crate) publication_revision: u64,
    pub(crate) action: PageAction,
    pub(crate) page: usize,
    pub(crate) page_size: usize,
    pub(crate) highlight: usize,
    pub(crate) candidate_count: usize,
    pub(crate) candidates: ContentDigest,
    pub(crate) preedit_utf16: u32,
    pub(crate) preedit: ContentDigest,
    pub(crate) commit_utf16: u32,
    pub(crate) commit: ContentDigest,
    pub(crate) parts: Vec<PartIdentity>,
    pub(crate) batch: Option<BatchKey>,
}

impl PageIdentity {
    /// 这一页携带的提交批次。同页重复只能核实这个已登记的原批。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn batch(&self) -> Option<BatchKey> {
        self.batch
    }

    /// 从一页应答构造身份。`incarnation` 由调用方从最近实例代取;
    /// 应答自带批次时优先使用批次里的实例代。
    pub(crate) fn from_reply(
        reply: &Reply,
        session: u64,
        incarnation: u64,
        client_id: u32,
        input_revision: u64,
    ) -> Self {
        let batch = reply.commit_batch.map(BatchKey::from);
        let incarnation = batch.map_or(incarnation, |key| key.incarnation);
        let mut commit = ContentDigest::new(0xC1);
        let mut commit_utf16 = 0u32;
        for text in &reply.commits {
            commit.push(text.as_bytes());
            commit.separator();
            commit_utf16 = commit_utf16.saturating_add(utf16_len(text));
        }
        let mut candidates = ContentDigest::new(0xCA);
        for candidate in &reply.candidates {
            candidates.push(candidate.as_bytes());
            candidates.separator();
        }
        let mut preedit = ContentDigest::new(0x9D);
        preedit.push(reply.preedit.as_bytes());
        let parts = reply
            .commit_parts
            .iter()
            .map(|part| {
                let mut text = ContentDigest::new(0x7A);
                text.push(part.text.as_bytes());
                PartIdentity {
                    instance: part.commit_id.instance,
                    counter: part.commit_id.counter,
                    ordinal: part.ordinal,
                    utf16_len: part.utf16_len,
                    text,
                }
            })
            .collect();
        Self {
            session,
            incarnation,
            client_id,
            input_revision,
            publication_revision: reply.publication_revision,
            action: PageAction::of(reply),
            page: reply.page,
            page_size: reply.page_size,
            highlight: reply.highlight,
            candidate_count: reply.candidates.len(),
            candidates,
            preedit_utf16: utf16_len(&reply.preedit),
            preedit,
            commit_utf16,
            commit,
            parts,
            batch,
        }
    }

    fn same_content(&self, other: &Self) -> bool {
        self.action == other.action
            && self.page == other.page
            && self.page_size == other.page_size
            && self.highlight == other.highlight
            && self.candidate_count == other.candidate_count
            && self.candidates == other.candidates
            && self.preedit_utf16 == other.preedit_utf16
            && self.preedit == other.preedit
            && self.commit_utf16 == other.commit_utf16
            && self.commit == other.commit
            && self.parts == other.parts
            && self.batch == other.batch
    }
}

/// 轮询/首键页的裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PageDecision {
    /// 首次见到这一页(或用户翻页/新输入),允许封口。
    Accept,
    /// 同一页重复到达,不重绘。
    Duplicate,
    /// 旧版本/旧输入页,拒绝。
    Stale,
    /// 同一输入代次内的改序或覆盖,拒绝。
    Reorder,
}

impl PageDecision {
    pub(crate) fn applied(self) -> bool {
        matches!(self, Self::Accept)
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::Reorder => "reorder",
        }
    }
}

/// 统一封页状态。只在本 STA 线程读写;`Shared` 里只有一份,
/// 首个键回包与轮询 `Sync` 走同一个封页代。
#[derive(Clone, Debug, Default)]
pub(crate) struct PageSeal {
    sealed: Option<PageIdentity>,
}

impl PageSeal {
    pub(crate) fn clear(&mut self) {
        self.sealed = None;
    }

    /// 已封页携带的提交批次;重复页只能核实这个原批。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn sealed_batch(&self) -> Option<BatchKey> {
        self.sealed.as_ref().and_then(PageIdentity::batch)
    }

    /// 组句已上屏:页可以重新封口。最近提交批次由账本单独去重。
    pub(crate) fn end_page(&mut self) {
        self.sealed = None;
    }

    /// 观察一页应答。只有 `Accept` 允许改候选 UI;`Duplicate` 只更新发布版本。
    pub(crate) fn observe(&mut self, page: PageIdentity) -> PageDecision {
        let Some(sealed) = &mut self.sealed else {
            self.sealed = Some(page);
            return PageDecision::Accept;
        };
        if sealed.incarnation > page.incarnation {
            // 旧服务实例的迟到页:绝不让它倒写新代。
            return PageDecision::Stale;
        }
        if sealed.session != page.session
            || sealed.client_id != page.client_id
            || sealed.incarnation != page.incarnation
        {
            // 重连/换线程/新服务实例:旧页作废,新页从零封口。
            self.sealed = Some(page);
            return PageDecision::Accept;
        }
        if sealed.input_revision != page.input_revision {
            // 输入真的变了(按键/编辑会话/用户翻页)才允许换页;旧版本仍不得倒写。
            if page.publication_revision < sealed.publication_revision {
                return PageDecision::Stale;
            }
            self.sealed = Some(page);
            return PageDecision::Accept;
        }
        // 同一输入代次:用户翻页是新意图(页号/页宽变化且发布版本前进)。
        let page_turn = sealed.page != page.page || sealed.page_size != page.page_size;
        if page_turn {
            if page.publication_revision <= sealed.publication_revision {
                return PageDecision::Stale;
            }
            self.sealed = Some(page);
            return PageDecision::Accept;
        }
        if page.publication_revision < sealed.publication_revision {
            return PageDecision::Stale;
        }
        if !sealed.same_content(&page) {
            // 同一输入代次内候选/内联/提交身份变化:改序或覆盖,一律拒绝。
            return PageDecision::Reorder;
        }
        if page.publication_revision > sealed.publication_revision {
            // 页内容完全相同,只推进版本,绝不重绘。
            sealed.publication_revision = page.publication_revision;
        }
        PageDecision::Duplicate
    }
}

// ---------------------------------------------------------------------------
// 提交三态账本
// ---------------------------------------------------------------------------

/// 单个提交片段的本地状态。只描述「写没写」,不携带正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommitState {
    /// 已登记,编辑会话尚未真正写回。
    Pending,
    /// 编辑会话真正写回成功,证明已入队。
    Applied,
    /// 上次写入明确零写(请求失败/会话取消):可在同一批次号下重试;
    /// 绝不晋升学习。
    FailedRetryable,
    /// 同批只有部分片段能确定写入,或写入范围/顺序不明。
    /// 绝不整批重写,也绝不晋升学习。
    PartialApplied,
    /// 旧文档/旧实例/旧页,禁止写入,证明按 Stale 回给 Server。
    RejectedStale,
}

impl WriteExecution {
    fn state(self) -> CommitState {
        match self {
            // 正文已经物理写入;收组句失败只影响学习证明,不允许整批重写。
            Self::Complete | Self::BodyAppliedPreeditFailed | Self::EndCompositionFailed => {
                CommitState::Applied
            }
            // 明确零写:请求失败或撤销发生在任何 SetText 之前,可以同批重试。
            Self::Failed | Self::Cancelled => CommitState::FailedRetryable,
            // 部分写入/范围不明:既不晋升,也不允许整批重写。
            Self::AppliedPartial { .. } | Self::Ambiguous => CommitState::PartialApplied,
            Self::Stale => CommitState::RejectedStale,
        }
    }

    /// 是否已经真的把正文写进了文档(可能未学习)。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn text_written(self) -> bool {
        matches!(
            self,
            Self::Complete
                | Self::BodyAppliedPreeditFailed
                | Self::EndCompositionFailed
                | Self::AppliedPartial { .. }
        )
    }
}

/// 观察一批提交时的门裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BatchGate {
    /// 全新批次,可以写。
    New,
    /// 同批次仍在途:不得重复写文档。
    InFlight,
    /// 同批次已经写回:不得重复写文档。
    AlreadyApplied,
    /// 同批次上次失败,可重试;拿到新 token。
    Retry,
    /// 批次已判旧或被拒:禁止写文档。
    Rejected,
}

/// 观察一页里的批次后的结果。
#[derive(Clone, Debug)]
pub(crate) struct ObservedBatch {
    pub(crate) gate: BatchGate,
    pub(crate) token: Option<u64>,
    /// 拒页时要同步回给 Server 的旧证明(未见提交不得再落文档)。
    pub(crate) ack: Option<CommitAckBatch>,
    pub(crate) reason: &'static str,
    /// 即使不学习/不确认,这段正文是否仍可安全上屏。
    /// 范围映射不一致时文字本身仍是用户提交;旧实例/旧文档则不可写。
    pub(crate) text_safe: bool,
}

/// 编辑会话拿到 token 后的裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Claim {
    /// 可以写。
    Ready,
    /// 已经写过,禁止重复写入。
    AlreadyApplied,
    /// 已判旧,禁止写入。
    Rejected,
    /// token 不存在/已回收。
    Unknown,
}

#[derive(Clone, Debug)]
struct LedgerEntry {
    batch: BatchKey,
    token: u64,
    id: WireCommitId,
    #[allow(dead_code)]
    ordinal: u32,
    index: usize,
    state: CommitState,
    acked: bool,
    observed_ms: u64,
}

/// 有界提交账本。以 Server 签发的批次号与片段身份为键,保证恰一次写入与
/// 恰一次确认;写回前只登记 `Pending`,编辑会话完成后才晋升 `Applied`。
#[derive(Debug)]
pub(crate) struct CommitLedger {
    entries: Vec<LedgerEntry>,
    next_token: u64,
    known_incarnation: u64,
    known_focus_epoch: u64,
    applied_batches: u64,
    rejected_batches: u64,
}

impl CommitLedger {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_token: 1,
            known_incarnation: 0,
            known_focus_epoch: 0,
            applied_batches: 0,
            rejected_batches: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn state_of(&self, id: WireCommitId) -> Option<CommitState> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.state)
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    fn new_token(&mut self) -> u64 {
        let token = self.next_token;
        self.next_token = self.next_token.saturating_add(1);
        token
    }

    /// 观察一页里的提交批次。范围不一致或实例/焦点代过期时只生成旧证明,
    /// 并且只生成一次:同一批次重复回包不会再产生重复确认。
    pub(crate) fn observe(
        &mut self,
        meta: Option<CommitBatchMeta>,
        parts: &[CommitPart],
        commit_text: &str,
        session: u64,
        now_ms: u64,
    ) -> Option<ObservedBatch> {
        let meta = meta?;
        if !parts.iter().any(|part| part.commit_id.is_assigned()) {
            return None;
        }
        let batch = BatchKey::from(meta);
        // 已登记的批次:在途/已写回/已判旧都直接返回,绝不重复写、重复确认。
        let mut found = false;
        let mut pending = false;
        let mut applied = false;
        let mut partial = false;
        let mut rejected = false;
        let mut token = None;
        let mut pending_since = 0u64;
        for entry in self.entries.iter().filter(|entry| entry.batch == batch) {
            found = true;
            pending |= entry.state == CommitState::Pending;
            applied |= entry.state == CommitState::Applied;
            partial |= entry.state == CommitState::PartialApplied;
            rejected |= entry.state == CommitState::RejectedStale;
            token.get_or_insert(entry.token);
            if entry.state == CommitState::Pending {
                pending_since = pending_since.max(entry.observed_ms);
            }
        }
        if found {
            // 在途太久(编辑会话被挂起/上下文断开):没有零写证据,绝不重写。
            let stalled = pending && now_ms.saturating_sub(pending_since) > PENDING_RETRY_MS;
            if applied {
                return Some(ObservedBatch {
                    gate: BatchGate::AlreadyApplied,
                    token: None,
                    ack: None,
                    reason: "同批次已写回",
                    text_safe: false,
                });
            }
            if partial {
                // 同批已经留下部分/不明写入:整批不得重写,也不补任何证明。
                return Some(ObservedBatch {
                    gate: BatchGate::AlreadyApplied,
                    token: None,
                    ack: None,
                    reason: "同批次部分已写",
                    text_safe: false,
                });
            }
            if rejected {
                return Some(ObservedBatch {
                    gate: BatchGate::Rejected,
                    token: None,
                    ack: None,
                    reason: "同批次已判旧",
                    text_safe: false,
                });
            }
            if pending && !stalled {
                return Some(ObservedBatch {
                    gate: BatchGate::InFlight,
                    token: None,
                    ack: None,
                    reason: "同批次在途",
                    text_safe: false,
                });
            }
            if stalled {
                // 编辑会话落下后没有回执:无法证明零写。判旧并回一次 Ambiguous,
                // 绝不猜测重打、绝不报 Applied。
                let ack = token.and_then(|token| self.reject(token, WriteExecution::Ambiguous));
                return Some(ObservedBatch {
                    gate: BatchGate::Rejected,
                    token: None,
                    ack,
                    reason: "写后结果不明",
                    text_safe: false,
                });
            }
            // 上次失败/取消且已经确认零写:先重做同一套写前校验,失败就判旧。
            if let Some((execution, reason)) =
                self.reject_reason(batch, parts, commit_text, session)
            {
                let ack = token.and_then(|token| self.reject(token, execution));
                return Some(ObservedBatch {
                    gate: BatchGate::Rejected,
                    token: None,
                    ack,
                    reason,
                    text_safe: execution == WriteExecution::Ambiguous,
                });
            }
            let token = self.new_token();
            for entry in self.entries.iter_mut().filter(|entry| entry.batch == batch) {
                entry.token = token;
                entry.state = CommitState::Pending;
                entry.acked = false;
                entry.observed_ms = now_ms;
            }
            return Some(ObservedBatch {
                gate: BatchGate::Retry,
                token: Some(token),
                ack: None,
                reason: "同批次重试",
                text_safe: true,
            });
        }
        // 新批次:会话号不符说明不是本会话的批次,不回任何证明。
        if batch.session != session {
            return Some(ObservedBatch {
                gate: BatchGate::Rejected,
                token: None,
                ack: None,
                reason: "会话不一致",
                text_safe: false,
            });
        }
        if let Some((execution, reason)) = self.reject_reason(batch, parts, commit_text, session) {
            // 首次见到就判旧:登记为已判旧并回一次证明,之后同批次不再回。
            let mut outcomes = Vec::new();
            let mut ack_index = 0usize;
            for part in parts {
                if !part.commit_id.is_assigned() {
                    continue;
                }
                self.entries.push(LedgerEntry {
                    batch,
                    token: 0,
                    id: part.commit_id,
                    ordinal: part.ordinal,
                    index: ack_index,
                    state: CommitState::RejectedStale,
                    acked: true,
                    observed_ms: now_ms,
                });
                outcomes.push((part.commit_id, execution.proof(ack_index)));
                ack_index += 1;
            }
            self.rejected_batches = self.rejected_batches.saturating_add(1);
            self.prune();
            return Some(ObservedBatch {
                gate: BatchGate::Rejected,
                token: None,
                ack: if outcomes.is_empty() {
                    None
                } else {
                    Some(ack_from(batch, outcomes))
                },
                reason,
                text_safe: execution == WriteExecution::Ambiguous,
            });
        }
        let token = self.new_token();
        let mut ack_index = 0usize;
        for part in parts {
            if !part.commit_id.is_assigned() {
                continue;
            }
            if self
                .entries
                .iter()
                .any(|entry| entry.batch == batch && entry.id == part.commit_id)
            {
                continue;
            }
            self.entries.push(LedgerEntry {
                batch,
                token,
                id: part.commit_id,
                ordinal: part.ordinal,
                index: ack_index,
                state: CommitState::Pending,
                acked: false,
                observed_ms: now_ms,
            });
            ack_index += 1;
        }
        self.prune();
        Some(ObservedBatch {
            gate: BatchGate::New,
            token: Some(token),
            ack: None,
            reason: "新批次",
            text_safe: true,
        })
    }

    /// 写前校验:会话实例代、焦点代、文本/片段跨度与顺序。
    /// 返回要回的证明类型与原因。
    fn reject_reason(
        &mut self,
        batch: BatchKey,
        parts: &[CommitPart],
        commit_text: &str,
        session: u64,
    ) -> Option<(WriteExecution, &'static str)> {
        if batch.session != session {
            return Some((WriteExecution::Stale, "会话不一致"));
        }
        if self.known_incarnation != 0 && batch.incarnation < self.known_incarnation {
            return Some((WriteExecution::Stale, "会话实例过期"));
        }
        if batch.incarnation == self.known_incarnation
            && self.known_focus_epoch != 0
            && batch.focus_epoch < self.known_focus_epoch
        {
            return Some((WriteExecution::Stale, "焦点代过期"));
        }
        if !parts_are_ordered(parts) {
            // 片段序号/身份重复或跳号:按动作表不一致处理,绝不写也不学。
            return Some((WriteExecution::Ambiguous, "片段顺序不一致"));
        }
        if !parts_cover_text(parts, commit_text) {
            // 文本与片段跨度对不上:只上屏,不学习;显式记旧证明。
            return Some((WriteExecution::Ambiguous, "写入范围不一致"));
        }
        if batch.incarnation > self.known_incarnation {
            self.known_incarnation = batch.incarnation;
            self.known_focus_epoch = batch.focus_epoch;
        } else {
            self.known_focus_epoch = self.known_focus_epoch.max(batch.focus_epoch);
        }
        None
    }

    /// 编辑会话开始前的门:同批次已写过/部分已写/已判旧/在途都不得再写文档。
    pub(crate) fn claim(&self, token: u64) -> Claim {
        let mut found = false;
        let mut pending = false;
        let mut applied = false;
        let mut rejected = false;
        for entry in self.entries.iter().filter(|entry| entry.token == token) {
            found = true;
            pending |= entry.state == CommitState::Pending;
            applied |= matches!(
                entry.state,
                CommitState::Applied | CommitState::PartialApplied
            );
            rejected |= entry.state == CommitState::RejectedStale;
        }
        if !found {
            Claim::Unknown
        } else if rejected {
            Claim::Rejected
        } else if applied {
            Claim::AlreadyApplied
        } else if pending {
            Claim::Ready
        } else {
            Claim::Unknown
        }
    }

    /// 编辑会话真正完成后调用。写回前绝不调用;返回恰好一次的确认批次。
    pub(crate) fn complete(
        &mut self,
        token: u64,
        execution: WriteExecution,
    ) -> Option<CommitAckBatch> {
        let state = execution.state();
        let mut outcomes = Vec::new();
        let mut batch = None;
        for entry in self.entries.iter_mut() {
            if entry.token != token {
                continue;
            }
            batch.get_or_insert(entry.batch);
            if entry.acked {
                continue;
            }
            entry.state = state;
            entry.acked = true;
            outcomes.push((entry.id, execution.proof(entry.index)));
        }
        let batch = batch?;
        if outcomes.is_empty() {
            return None;
        }
        if state == CommitState::Applied {
            self.applied_batches = self.applied_batches.saturating_add(1);
        } else if state == CommitState::RejectedStale {
            self.rejected_batches = self.rejected_batches.saturating_add(1);
        }
        Some(ack_from(batch, outcomes))
    }

    /// 拒页/写前校验失败:同批次尚未写入的片段全部判旧,并生成旧证明。
    /// 已经真实写回的片段不会被改判,也不会重复确认。
    pub(crate) fn reject(
        &mut self,
        token: u64,
        execution: WriteExecution,
    ) -> Option<CommitAckBatch> {
        let mut outcomes = Vec::new();
        let mut batch = None;
        for entry in self.entries.iter_mut() {
            if entry.token != token {
                continue;
            }
            batch.get_or_insert(entry.batch);
            if entry.acked || entry.state.text_written() {
                continue;
            }
            entry.state = CommitState::RejectedStale;
            entry.acked = true;
            outcomes.push((entry.id, execution.proof(entry.index)));
        }
        let batch = batch?;
        if !outcomes.is_empty() {
            self.rejected_batches = self.rejected_batches.saturating_add(1);
        }
        if outcomes.is_empty() {
            return None;
        }
        Some(ack_from(batch, outcomes))
    }

    /// 已确认的批次数与拒收批次数;只作零正文日志。
    pub(crate) fn counters(&self) -> (u64, u64) {
        (self.applied_batches, self.rejected_batches)
    }

    /// 账本有界:先回收已确认的旧条目,再把仍在途的最老批次判旧。
    fn prune(&mut self) {
        if self.entries.len() <= MAX_LEDGER_ENTRIES {
            return;
        }
        let mut index = 0;
        while self.entries.len() > MAX_LEDGER_ENTRIES && index < self.entries.len() {
            if self.entries[index].state == CommitState::Pending {
                index += 1;
            } else {
                self.entries.remove(index);
            }
        }
        while self.entries.len() > MAX_LEDGER_ENTRIES {
            let token = self.entries[0].token;
            let _ = self.reject(token, WriteExecution::Stale);
            self.entries
                .retain(|entry| entry.state == CommitState::Pending);
        }
    }
}

impl Default for CommitLedger {
    fn default() -> Self {
        Self::new()
    }
}

/// 账本条目上限:远大于任何一次真实停顿的批次量,同时给恶意/损坏对端封顶。
const MAX_LEDGER_ENTRIES: usize = 256;
/// 一个 `Pending` 批次在编辑会话迟迟不执行时的重试窗口。超过后允许同一
/// 批次号重试;旧 token 的编辑会话即使迟到也只会拿到 `Unknown` 并跳过,
/// 不会重复写入。
const PENDING_RETRY_MS: u64 = 2_000;

fn ack_from(batch: BatchKey, outcomes: Vec<(WireCommitId, WireWriteProof)>) -> CommitAckBatch {
    CommitAckBatch {
        session: batch.session,
        incarnation: batch.incarnation,
        focus_epoch: batch.focus_epoch,
        batch_id: batch.batch_id,
        outcomes,
    }
}

trait CommitStateExt {
    fn text_written(self) -> bool;
}

impl CommitStateExt for CommitState {
    fn text_written(self) -> bool {
        matches!(self, CommitState::Applied | CommitState::PartialApplied)
    }
}

/// 片段顺序与身份必须完整:0 基连续序号、互不重复的 `commit_id`,
/// 每个 `utf16_len` 与文本跨度一致。
fn parts_are_ordered(parts: &[CommitPart]) -> bool {
    let mut seen = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        if part.ordinal != index as u32 {
            return false;
        }
        if part.utf16_len as usize != part.text.encode_utf16().count() {
            return false;
        }
        if seen.contains(&part.commit_id) {
            return false;
        }
        seen.push(part.commit_id);
    }
    true
}

/// 片段拼接是否精确覆盖提交文本:逐段文本、UTF-16 跨度与顺序都要对得上。
fn parts_cover_text(parts: &[CommitPart], text: &str) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let mut offset = 0usize;
    for part in parts {
        if part.utf16_len as usize != part.text.encode_utf16().count() {
            return false;
        }
        let end = match offset.checked_add(part.utf16_len as usize) {
            Some(end) => end,
            None => return false,
        };
        if end > utf16.len() {
            return false;
        }
        if !part
            .text
            .encode_utf16()
            .eq(utf16[offset..end].iter().copied())
        {
            return false;
        }
        offset = end;
    }
    offset == utf16.len()
}

fn utf16_len(text: &str) -> u32 {
    u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX)
}

// ---------------------------------------------------------------------------
// 写回前文档锚点校验
// ---------------------------------------------------------------------------

/// 一次写回开始前的锚点事实。纯值对象,便于在 Linux 上覆盖全部分支。
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteAnchor {
    /// 本线程会话号。
    pub(crate) session: u64,
    pub(crate) batch_session: u64,
    /// 当前已知会话实例代(0 = 未知)。
    pub(crate) incarnation: u64,
    pub(crate) batch_incarnation: u64,
    pub(crate) known_incarnation: u64,
    pub(crate) focus_epoch: u64,
    pub(crate) batch_focus_epoch: u64,
    /// 写回目标上下文(`as_raw()`);失焦落定时是旧上下文。
    pub(crate) context: usize,
    /// 当前活跃上下文(`None` = 已失焦/已切换)。
    pub(crate) live_context: Option<usize>,
    pub(crate) allow_stale_context: bool,
    /// 提交片段声明的 UTF-16 跨度与正文实际跨度。
    pub(crate) expected_utf16: u32,
    pub(crate) actual_utf16: u32,
}

/// 写回前校验的裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AnchorVerdict {
    Ready,
    /// 会话/实例/焦点/文档锚点过期:不得写文档。
    Stale(&'static str),
    /// 文本与片段跨度不一致:可以上屏,但绝不学习。
    RangeMismatch,
}

/// 先核会话实例代、焦点代、文档锚点,再核写入范围与批次号。
pub(crate) fn validate_anchor(anchor: &WriteAnchor) -> AnchorVerdict {
    if anchor.session != anchor.batch_session {
        return AnchorVerdict::Stale("会话不一致");
    }
    if anchor.incarnation != 0 && anchor.batch_incarnation != anchor.incarnation {
        return AnchorVerdict::Stale("会话实例代不一致");
    }
    if anchor.known_incarnation != 0 && anchor.incarnation < anchor.known_incarnation {
        return AnchorVerdict::Stale("会话实例代过期");
    }
    if anchor.focus_epoch != 0 && anchor.batch_focus_epoch != anchor.focus_epoch {
        return AnchorVerdict::Stale("焦点代不一致");
    }
    if !anchor.allow_stale_context && anchor.live_context != Some(anchor.context) {
        return AnchorVerdict::Stale("文档锚点已切换");
    }
    if anchor.expected_utf16 != anchor.actual_utf16 {
        return AnchorVerdict::RangeMismatch;
    }
    AnchorVerdict::Ready
}

// ---------------------------------------------------------------------------
// 回调绝对截止:首个相关回调建立,同一意图内只收紧不放宽
// ---------------------------------------------------------------------------

/// 一次按键链路的预算。Key 与它自己的失焦落定共用这 50ms 热路径预算。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const KEY_CALLBACK_BUDGET_MS: u64 = 50;
/// 停顿轮询 `Sync` 的预算。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const SYNC_CALLBACK_BUDGET_MS: u64 = 300;
/// 模式/焦点/候选控制回调的预算。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CONTROL_CALLBACK_BUDGET_MS: u64 = 300;

/// 回调类别。同一输入代次内的 Key → Settle 复用同一截止;
/// Sync/Mode/Focus 各自是新的回调链。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum CallbackKind {
    Key,
    Sync,
    Mode,
    Focus,
    #[allow(dead_code)]
    Settle,
    Context,
    Control,
}

impl CallbackKind {
    fn shares_with(self, previous: Self) -> bool {
        matches!(
            (previous, self),
            (Self::Key, Self::Settle) | (Self::Settle, Self::Key)
        )
    }
}

/// 一次回调链的绝对截止。`deadline_ms` 一旦建立只减不增;
/// `seq` 是本链内第几次出站请求,用于按原 seq 取回信封。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CallbackClock {
    kind: CallbackKind,
    epoch: u64,
    revision: u64,
    started_ms: u64,
    deadline_ms: u64,
    seq: u64,
}

impl CallbackClock {
    pub(crate) fn begin(
        kind: CallbackKind,
        now_ms: u64,
        epoch: u64,
        revision: u64,
        budget_ms: u64,
    ) -> Self {
        Self {
            kind,
            epoch,
            revision,
            started_ms: now_ms,
            deadline_ms: now_ms.saturating_add(budget_ms),
            seq: 0,
        }
    }

    /// 同一回调链可复用:同一焦点代、同一本地修订,且类别相容或仍在期内。
    pub(crate) fn reusable(
        &self,
        kind: CallbackKind,
        now_ms: u64,
        epoch: u64,
        revision: u64,
    ) -> bool {
        self.epoch == epoch
            && self.revision == revision
            && now_ms < self.deadline_ms
            && (self.kind == kind || self.kind.shares_with(kind))
    }

    /// 领一张票。新请求的预算只能收紧已有截止,绝不把已建立的截止往后推。
    pub(crate) fn ticket(&mut self, now_ms: u64, budget_ms: u64) -> CallbackTicket {
        self.seq = self.seq.wrapping_add(1);
        let proposed = now_ms.saturating_add(budget_ms);
        if proposed < self.deadline_ms {
            self.deadline_ms = proposed;
        }
        CallbackTicket {
            seq: self.seq,
            connection: 0,
            kind: self.kind,
            epoch: self.epoch,
            revision: self.revision,
            started_ms: self.started_ms,
            deadline_ms: self.deadline_ms,
        }
    }

    #[cfg(test)]
    pub(crate) fn expired(&self, now_ms: u64) -> bool {
        now_ms >= self.deadline_ms
    }
}

/// 一张出站票。应答必须带同一条链的连接/实例/序号才能落地。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CallbackTicket {
    pub(crate) seq: u64,
    pub(crate) connection: u64,
    pub(crate) kind: CallbackKind,
    pub(crate) epoch: u64,
    pub(crate) revision: u64,
    pub(crate) started_ms: u64,
    pub(crate) deadline_ms: u64,
}

impl CallbackTicket {
    pub(crate) fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.deadline_ms.saturating_sub(now_ms)
    }
}

// ---------------------------------------------------------------------------
// 统一验票:连接/实例/序号/意图/页代/动作全表/隐私/焦点代
// ---------------------------------------------------------------------------

/// 本地视角。调用方从 `Shared` 取值,这一层不依赖 Win32。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LocalView {
    /// 本地连接代(重连即递增)。
    pub(crate) connection: u64,
    /// 已知服务端会话实例代(0 = 未知)。
    pub(crate) instance: u64,
    /// 已知焦点代(0 = 未知)。
    pub(crate) focus_epoch: u64,
    /// 本地输入代次。
    pub(crate) input_epoch: u64,
    /// 写回目标文档;``None`` 表示当前没有可写文档。
    pub(crate) document: Option<usize>,
    /// 原文档是否仍是活的焦点文档。
    pub(crate) document_alive: bool,
    /// 当前连接是否通过 v6/对端身份授权。
    pub(crate) authorized: bool,
    /// 当前输入范围的隐私三态。
    pub(crate) privacy: lueying_protocol::WirePrivacyState,
}

/// 应答里可见的身份事实。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReplyView {
    pub(crate) instance: u64,
    pub(crate) focus_epoch: u64,
    pub(crate) publication_revision: u64,
    pub(crate) batch: Option<BatchKey>,
    pub(crate) commits: usize,
    pub(crate) preedit_len: usize,
}

impl ReplyView {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn from_reply(reply: &Reply, known_instance: u64) -> Self {
        let batch = reply.commit_batch.map(BatchKey::from);
        Self {
            instance: batch.map_or(known_instance, |key| key.incarnation),
            focus_epoch: batch.map_or(0, |key| key.focus_epoch),
            publication_revision: reply.publication_revision,
            batch,
            commits: reply.commits.len(),
            preedit_len: reply.preedit.chars().count(),
        }
    }
}

/// 拒收的作用域。Stale/Reorder 必须同时拒 UI、preedit 与同批新提交。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RejectScope {
    pub(crate) ui: bool,
    pub(crate) preedit: bool,
    pub(crate) commits: bool,
    pub(crate) reason: &'static str,
}

impl RejectScope {
    pub(crate) fn all(reason: &'static str) -> Self {
        Self {
            ui: true,
            preedit: true,
            commits: true,
            reason,
        }
    }
}

/// 统一验票结论。只有 `Accept` / `Duplicate` 允许进入后续 `Shared` 更新;
/// `Duplicate` 只允许核实已登记的原批。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReplyVerdict {
    Accept,
    #[cfg_attr(not(windows), allow(dead_code))]
    Duplicate {
        original_batch: Option<BatchKey>,
    },
    Reject(RejectScope),
}

impl ReplyVerdict {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Duplicate { .. } => "duplicate",
            Self::Reject(scope) => scope.reason,
        }
    }
    /// 允许同步中/英与全/半等全局状态(不碰文档)。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn allows_global(self) -> bool {
        match self {
            Self::Accept | Self::Duplicate { .. } => true,
            Self::Reject(scope) => !scope.ui,
        }
    }
    /// 允许写提交正文。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn commits_allowed(self) -> bool {
        match self {
            Self::Accept | Self::Duplicate { .. } => true,
            Self::Reject(scope) => !scope.commits,
        }
    }
    /// 允许写内联文本。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn preedit_allowed(self) -> bool {
        match self {
            Self::Accept | Self::Duplicate { .. } => true,
            Self::Reject(scope) => !scope.preedit,
        }
    }

    /// 页代裁决为重复时,只把结论收敛为「核实已登记原批」,不放宽也不拒收。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn with_page(
        self,
        decision: PageDecision,
        original_batch: Option<BatchKey>,
    ) -> Self {
        match (self, decision) {
            (Self::Accept, PageDecision::Duplicate) => Self::Duplicate { original_batch },
            (verdict, _) => verdict,
        }
    }
}

/// 应答验票。顺序固定:授权 → 连接代 → 序号 → 实例代 → 焦点代 →
/// 输入意图/文档 → 隐私 → 动作全表。任何一步不过都返回拒收,调用方
/// 不得再改 `Shared`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_reply(
    ticket: &CallbackTicket,
    seq: u64,
    last_seq: u64,
    local: &LocalView,
    view: &ReplyView,
    action: ActionTableVerdict,
) -> ReplyVerdict {
    if !local.authorized {
        return ReplyVerdict::Reject(RejectScope::all("连接未授权"));
    }
    if ticket.connection != 0 && ticket.connection != local.connection {
        return ReplyVerdict::Reject(RejectScope::all("连接代不一致"));
    }
    if ticket.epoch != local.input_epoch {
        return ReplyVerdict::Reject(RejectScope::all("回调代已切换"));
    }
    // seq 是连接内全局请求序号(R18I 票据);旧序号/重放一律拒绝。
    if seq != 0 && seq < last_seq {
        return ReplyVerdict::Reject(RejectScope::all("请求序号倒流"));
    }
    if local.instance != 0 && view.instance != 0 && view.instance != local.instance {
        return ReplyVerdict::Reject(RejectScope::all("会话实例代不一致"));
    }
    if local.focus_epoch != 0 && view.focus_epoch != 0 && view.focus_epoch != local.focus_epoch {
        return ReplyVerdict::Reject(RejectScope::all("焦点代不一致"));
    }
    if local.document.is_some() && !local.document_alive {
        return ReplyVerdict::Reject(RejectScope::all("原文档已失效"));
    }
    if !local.privacy.allows_composition() {
        return ReplyVerdict::Reject(RejectScope::all("私密范围"));
    }
    match action {
        ActionTableVerdict::Complete => {}
        ActionTableVerdict::Empty => {
            // 空页只允许模式/候选控制,不能带正文。
            if view.commits > 0 || view.preedit_len > 0 {
                return ReplyVerdict::Reject(RejectScope::all("空页携带正文"));
            }
        }
        ActionTableVerdict::Invalid(reason) => {
            return ReplyVerdict::Reject(RejectScope::all(reason));
        }
    }
    ReplyVerdict::Accept
}

/// 全部动作表校验结论。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActionTableVerdict {
    /// 有提交/内联/候选,且逐项一致。
    Complete,
    /// 空页(没有提交、内联、候选)。
    Empty,
    /// 动作表不完整/顺序不一致/越界。
    Invalid(&'static str),
}

/// 校验收包里的**整张**动作表:提交片段逐项覆盖且顺序一致、候选表
/// 不越界。任何一项不一致都不允许写文档或改 UI。
pub(crate) fn validate_action_table(reply: &Reply) -> ActionTableVerdict {
    if reply.passthrough && (!reply.commits.is_empty() || !reply.preedit.is_empty()) {
        return ActionTableVerdict::Invalid("直通页携带正文");
    }
    if reply.commits.is_empty() {
        if !reply.commit_parts.is_empty() {
            return ActionTableVerdict::Invalid("空提交携带片段");
        }
    } else {
        if reply.commit_parts.len() != reply.commits.len() {
            return ActionTableVerdict::Invalid("片段数量不一致");
        }
        for (index, part) in reply.commit_parts.iter().enumerate() {
            if part.text != reply.commits[index] {
                return ActionTableVerdict::Invalid("片段正文错位");
            }
            if part.ordinal != index as u32 {
                return ActionTableVerdict::Invalid("片段序号错位");
            }
            if part.utf16_len as usize != part.text.encode_utf16().count() {
                return ActionTableVerdict::Invalid("片段跨度不一致");
            }
        }
        if reply.commit_batch.is_some() && !parts_are_ordered(&reply.commit_parts) {
            return ActionTableVerdict::Invalid("片段身份或顺序重复");
        }
    }
    if !reply.candidates.is_empty() {
        if reply.page_size == 0 {
            return ActionTableVerdict::Invalid("候选页宽为 0");
        }
        if reply.page.checked_mul(reply.page_size).is_none() {
            return ActionTableVerdict::Invalid("候选页号溢出");
        }
        if reply.highlight >= reply.candidates.len() {
            return ActionTableVerdict::Invalid("高亮越界");
        }
        if reply
            .candidates
            .iter()
            .any(|candidate| candidate.is_empty())
        {
            return ActionTableVerdict::Invalid("空候选");
        }
    }
    if reply.commits.is_empty() && reply.preedit.is_empty() && reply.candidates.is_empty() {
        ActionTableVerdict::Empty
    } else {
        ActionTableVerdict::Complete
    }
}

// ---------------------------------------------------------------------------
// 编辑发起时捕获与 DoEditSession 重验
// ---------------------------------------------------------------------------

/// 一个提交片段的顺序事实。只含身份与长度,不含正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PartOrder {
    pub(crate) instance: u64,
    pub(crate) counter: u64,
    pub(crate) ordinal: u32,
    pub(crate) utf16_len: u32,
}

impl PartOrder {
    pub(crate) fn capture(parts: &[CommitPart]) -> Vec<Self> {
        parts
            .iter()
            .map(|part| Self {
                instance: part.commit_id.instance,
                counter: part.commit_id.counter,
                ordinal: part.ordinal,
                utf16_len: part.utf16_len,
            })
            .collect()
    }

    /// 捕获时的片段顺序与当前应答逐项一致。
    pub(crate) fn matches(parts: &[CommitPart], order: &[PartOrder]) -> bool {
        parts.len() == order.len()
            && parts.iter().zip(order).all(|(part, captured)| {
                part.commit_id.instance == captured.instance
                    && part.commit_id.counter == captured.counter
                    && part.ordinal == captured.ordinal
                    && part.utf16_len == captured.utf16_len
            })
    }
}

/// 编辑发起时捕获的文档/组句/修订/片段顺序。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditCapture {
    pub(crate) document: usize,
    pub(crate) context_epoch: u64,
    pub(crate) revision: u64,
    pub(crate) composition: Option<usize>,
    pub(crate) composition_context: Option<usize>,
    pub(crate) preedit: String,
    pub(crate) commit_utf16: u32,
    pub(crate) parts: Vec<PartOrder>,
    pub(crate) allow_stale: bool,
}

/// DoEditSession 里重新观察到的现场。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EditLive {
    pub(crate) document: usize,
    pub(crate) context_epoch: u64,
    pub(crate) revision: u64,
    pub(crate) composition: Option<usize>,
    pub(crate) composition_context: Option<usize>,
    /// 禁读时只按原文档、原组句与同一修订核验，禁止把读取失败当成禁读。
    pub(crate) without_read: bool,
    /// 组句范围文本是否仍等于捕获时的 preedit。`None` = 无法核实。
    pub(crate) composition_text_ok: Option<bool>,
    /// 插入路径下选区是否仍为空。`None` = 无法核实。
    pub(crate) selection_empty: Option<bool>,
    /// 写回目标是否仍是当前文档。
    pub(crate) document_is_current: bool,
}

/// 编辑会话重验结论。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EditVerdict {
    pub(crate) write_commit: bool,
    pub(crate) write_preedit: bool,
    pub(crate) execution: Option<WriteExecution>,
    pub(crate) reason: &'static str,
}

impl EditVerdict {
    pub(crate) fn ready() -> Self {
        Self {
            write_commit: true,
            write_preedit: true,
            execution: None,
            reason: "ready",
        }
    }

    fn stale(reason: &'static str) -> Self {
        Self {
            write_commit: false,
            write_preedit: false,
            execution: Some(WriteExecution::Stale),
            reason,
        }
    }

    fn commit_only(reason: &'static str) -> Self {
        Self {
            write_commit: true,
            write_preedit: false,
            execution: None,
            reason,
        }
    }

    pub(crate) fn rejected(self) -> bool {
        !self.write_commit && !self.write_preedit
    }
}

/// 重验锚点、范围、完整片段拼接与顺序。纯函数,Linux 可直接覆盖。
pub(crate) fn verify_edit(
    capture: &EditCapture,
    live: &EditLive,
    parts: &[CommitPart],
    commit: Option<&str>,
) -> EditVerdict {
    if capture.document != live.document {
        return EditVerdict::stale("文档已切换");
    }
    if capture.context_epoch != live.context_epoch {
        return EditVerdict::stale("焦点代已切换");
    }
    if live.without_read
        && (capture.revision != live.revision
            || capture.composition != live.composition
            || capture.composition_context != live.composition_context
            || !live.document_is_current
            || live.document == 0)
    {
        return EditVerdict::stale("禁读范围的写回身份已变");
    }
    if !capture.allow_stale && (!live.document_is_current || live.document == 0) {
        return EditVerdict::stale("目标文档已失效");
    }
    if !capture.allow_stale {
        match (capture.composition, live.composition) {
            // 捕获的组句已经被前一个编辑会话正常收束:文档/修订/片段仍然有效,
            // 允许继续把已取到的正文落下;内联文本按下面的「不可核实」处理。
            (Some(_), None) => {}
            // 换成了另一个组句(新输入已经起头):绝不覆盖。
            (Some(captured), Some(current)) if captured != current => {
                return EditVerdict::stale("组句已切换");
            }
            (Some(_), Some(_)) => {
                if capture.composition_context != live.composition_context {
                    return EditVerdict::stale("组句上下文已切换");
                }
            }
            (None, Some(_)) => return EditVerdict::stale("新组句已起"),
            (None, None) => {}
        }
    }
    // 片段必须仍然按捕获时的身份、序号、跨度完整拼接成提交正文。
    if !PartOrder::matches(parts, &capture.parts) {
        return EditVerdict {
            write_commit: false,
            write_preedit: false,
            execution: Some(WriteExecution::Ambiguous),
            reason: "片段顺序不一致",
        };
    }
    if let Some(commit) = commit
        && (!parts_cover_text(parts, commit)
            || u32::try_from(commit.encode_utf16().count()).ok() != Some(capture.commit_utf16))
    {
        return EditVerdict {
            write_commit: false,
            write_preedit: false,
            execution: Some(WriteExecution::Ambiguous),
            reason: "片段拼接不一致",
        };
    }
    if !capture.allow_stale
        && capture.composition.is_some()
        && live.composition_text_ok == Some(false)
    {
        // 组句正文已被宿主改动:不能把旧 preedit 写回去,但已取到的 commit
        // 仍按捕获范围上屏。
        return EditVerdict::commit_only("组句正文已变");
    }
    if !capture.allow_stale
        && capture.composition.is_none()
        && live.selection_empty == Some(false)
        && capture.revision != live.revision
    {
        // 插入路径下输入代次与选区同时变了:提交落点不再可核实。
        // 修订未变时的非空选区是用户选定的替换目标,按 TSF 语义正常落点。
        return EditVerdict::stale("选区已随新输入改变");
    }
    if !live.without_read
        && !capture.allow_stale
        && capture.composition.is_some()
        && live.composition_text_ok.is_none()
    {
        // 无法重读组句正文:只落已经按范围校验过的 commit。
        return EditVerdict::commit_only("组句正文不可核实");
    }
    if capture.revision != live.revision {
        // 输入又前进了:只允许把已经取到的上屏文本落下,不再写旧内联。
        return EditVerdict::commit_only("输入代次已变");
    }
    EditVerdict::ready()
}

// ---------------------------------------------------------------------------
// 回调重入闸
// ---------------------------------------------------------------------------

/// 同一 STA 线程的按键回调重入闸。进入失败表示已有同键回调在执行,
/// 后来的回调必须直接放行而不是重复消费;离开必须与进入成对。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ReentryGate {
    depth: u32,
}

impl ReentryGate {
    pub(crate) fn enter(&mut self) -> bool {
        if self.depth != 0 {
            return false;
        }
        self.depth = 1;
        true
    }

    pub(crate) fn leave(&mut self) {
        self.depth = 0;
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> bool {
        self.depth != 0
    }
}

// ---------------------------------------------------------------------------
// Uncertain 待核本:按原 seq 查询,无证据置 Unresolved
// ---------------------------------------------------------------------------

/// 对原 seq 的内存回执。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Receipt {
    /// 服务端确认原请求已应用。
    Applied,
    /// 服务端确认未应用;`document_alive` 表示原文档仍活。
    NotApplied { document_alive: bool },
    /// 只知道越过提交边界,回执不可核实。
    SubmittedUnknown,
    /// 没有回执/窗口已过。
    Missing,
}

/// 核实的终局。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Resolution {
    /// 原请求已被服务端应用。不学,也不重打。
    Confirmed,
    /// 确认未应用且文档仍活:允许补交一次。
    Resubmitted,
    /// 无证据:留失败分母,阻断宿主放行。
    Unresolved(&'static str),
    /// 已核过或序号不存在。
    AlreadySettled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UncertainState {
    Open,
    Resubmitted,
    Resolved,
    Unresolved,
}

#[derive(Clone, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
struct UncertainEntry {
    seq: u64,
    instance: u64,
    focus_epoch: u64,
    document: usize,
    kind: CallbackKind,
    attempts: u8,
    state: UncertainState,
}

/// 有界待核本。只保存序号/代次/文档句柄,不含任何正文。
#[derive(Debug, Default)]
pub(crate) struct UncertainBook {
    entries: VecDeque<UncertainEntry>,
    resolved: u64,
    unresolved: u64,
    resubmitted: u64,
    dropped: u64,
}

impl UncertainBook {
    pub(crate) fn note(
        &mut self,
        seq: u64,
        instance: u64,
        focus_epoch: u64,
        document: usize,
        kind: CallbackKind,
    ) -> bool {
        if self.entries.iter().any(|entry| entry.seq == seq) {
            return false;
        }
        while self.entries.len() >= MAX_UNCERTAIN_ENTRIES {
            let entry = self.entries.pop_front().expect("长度已检查");
            if matches!(
                entry.state,
                UncertainState::Open | UncertainState::Resubmitted
            ) {
                self.unresolved = self.unresolved.saturating_add(1);
            }
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(UncertainEntry {
            seq,
            instance,
            focus_epoch,
            document,
            kind,
            attempts: 0,
            state: UncertainState::Open,
        });
        true
    }

    /// 按原 seq 核实。只有确认「未应用 + 原文档仍活 + 同代次」才允许补交一次。
    pub(crate) fn settle(
        &mut self,
        seq: u64,
        receipt: Receipt,
        instance: u64,
        focus_epoch: u64,
        document_alive: bool,
    ) -> Resolution {
        let Some(index) = self.entries.iter().position(|entry| entry.seq == seq) else {
            return Resolution::AlreadySettled;
        };
        if self.entries[index].state != UncertainState::Open {
            return Resolution::AlreadySettled;
        }
        let entry = self.entries[index].clone();
        if entry.instance != instance || entry.focus_epoch != focus_epoch {
            self.settle_as(seq, UncertainState::Unresolved);
            self.unresolved = self.unresolved.saturating_add(1);
            return Resolution::Unresolved("旧代次无证据");
        }
        if !document_alive {
            self.settle_as(seq, UncertainState::Unresolved);
            self.unresolved = self.unresolved.saturating_add(1);
            return Resolution::Unresolved("原文档已失效");
        }
        match receipt {
            Receipt::Applied => {
                self.settle_as(seq, UncertainState::Resolved);
                self.resolved = self.resolved.saturating_add(1);
                Resolution::Confirmed
            }
            Receipt::NotApplied {
                document_alive: true,
            } if entry.attempts == 0 => {
                if let Some(entry) = self.entries.iter_mut().find(|entry| entry.seq == seq) {
                    entry.attempts = 1;
                    entry.state = UncertainState::Resubmitted;
                }
                self.resubmitted = self.resubmitted.saturating_add(1);
                Resolution::Resubmitted
            }
            Receipt::NotApplied { .. } => {
                self.settle_as(seq, UncertainState::Unresolved);
                self.unresolved = self.unresolved.saturating_add(1);
                Resolution::Unresolved("补交已用尽或文档已失效")
            }
            Receipt::SubmittedUnknown | Receipt::Missing => {
                self.settle_as(seq, UncertainState::Unresolved);
                self.unresolved = self.unresolved.saturating_add(1);
                Resolution::Unresolved("无可核实回执")
            }
        }
    }

    fn settle_as(&mut self, seq: u64, state: UncertainState) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.seq == seq) {
            entry.state = state;
        }
    }

    /// 补交后收到可核实回包:标记已解决,不产生旧代学习。
    pub(crate) fn confirm(&mut self, seq: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.seq == seq)
            && matches!(
                entry.state,
                UncertainState::Open | UncertainState::Resubmitted
            )
        {
            entry.state = UncertainState::Resolved;
            self.resolved = self.resolved.saturating_add(1);
        }
    }

    /// 补交后仍无可核实回包:计入失败分母。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn fail(&mut self, seq: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.seq == seq)
            && matches!(
                entry.state,
                UncertainState::Open | UncertainState::Resubmitted
            )
        {
            entry.state = UncertainState::Unresolved;
            self.unresolved = self.unresolved.saturating_add(1);
        }
    }

    /// 补交不可行/失败:把仍未决的条目计入失败分母。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn unresolve(&mut self, seq: u64, _reason: &'static str) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.seq == seq)
            && matches!(
                entry.state,
                UncertainState::Open | UncertainState::Resubmitted
            )
        {
            entry.state = UncertainState::Unresolved;
            self.unresolved = self.unresolved.saturating_add(1);
        }
    }

    /// 是否必须阻断宿主放行:还有未决/未核实的原请求。
    pub(crate) fn blocking(&self) -> bool {
        self.entries.iter().any(|entry| {
            matches!(
                entry.state,
                UncertainState::Open | UncertainState::Resubmitted
            )
        })
    }

    /// 焦点/文档切换:旧文档的未决请求一律计入失败分母,不再阻断新文档。
    pub(crate) fn abandon(&mut self, _reason: &'static str) -> usize {
        let mut abandoned = 0;
        for entry in &mut self.entries {
            if matches!(
                entry.state,
                UncertainState::Open | UncertainState::Resubmitted
            ) {
                entry.state = UncertainState::Unresolved;
                self.unresolved = self.unresolved.saturating_add(1);
                abandoned += 1;
            }
        }
        abandoned
    }

    /// 可核实的原请求序号(用于下一轮 Sync 查询回执)。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn open(&self) -> Vec<(u64, CallbackKind, u8, usize)> {
        self.entries
            .iter()
            .filter(|entry| entry.state == UncertainState::Open)
            .map(|entry| (entry.seq, entry.kind, entry.attempts, entry.document))
            .collect()
    }

    pub(crate) fn counters(&self) -> (u64, u64, u64, u64) {
        (
            self.resolved,
            self.unresolved,
            self.resubmitted,
            self.dropped,
        )
    }
}

/// 待核本上限;超出时最老的未决请求计失败,绝不无限占用。
const MAX_UNCERTAIN_ENTRIES: usize = 16;

// ---------------------------------------------------------------------------
// 请求消费分类:可安全透传 vs 已消费待核实
// ---------------------------------------------------------------------------

/// 一次管道请求的结局。按键线程据此决定是本地透传,还是必须吃掉这个键。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum RequestFate {
    /// 没有发请求(无连接/连接已被占用):尚未消费,可安全透传。
    #[default]
    NotAttempted,
    /// 请求完整写出并收到应答。
    Confirmed,
    /// 请求没有完整写出:服务端不可能消费,可安全本地透传。
    NotConsumed,
    /// 请求已完整写出但没有拿到应答:已消费待核实,禁止透传同一键。
    ConsumedUnverified,
}

impl RequestFate {
    /// 只有「已消费待核实」必须吃掉键;其余都可以安全本地透传。
    #[cfg(test)]
    pub(crate) fn blocks_passthrough(self) -> bool {
        self == Self::ConsumedUnverified
    }
}

/// 根据写出的字节数与是否拿到应答分类。
///
/// 只有整帧都写完,服务端才可能解出这条请求;半帧会被服务端当坏帧断开,
/// 此时尚未消费,可以安全透传。
#[cfg(test)]
pub(crate) fn classify_request_fate(
    written: Option<usize>,
    expected: usize,
    replied: bool,
) -> RequestFate {
    if replied {
        RequestFate::Confirmed
    } else if written == Some(expected) {
        RequestFate::ConsumedUnverified
    } else {
        RequestFate::NotConsumed
    }
}

#[cfg(test)]
mod tests {
    use lueying_protocol::{CommitBatchMeta, CommitPart, Reply, WireCommitId, WireWriteProof};

    use super::*;

    const META: CommitBatchMeta = CommitBatchMeta {
        session: 11,
        incarnation: 3,
        focus_epoch: 5,
        batch_id: 9,
    };

    fn part(instance: u64, counter: u64, text: &str, ordinal: u32) -> CommitPart {
        CommitPart::new(WireCommitId { instance, counter }, text, ordinal)
    }

    fn batch(execution: WriteExecution, parts: &[CommitPart]) -> CommitAckBatch {
        ack_batch(Some(META), parts, execution).expect("应生成确认批次")
    }

    /// 每个可确认片段恰好出现一次,顺序与片段一致。
    fn assert_once(batch: &CommitAckBatch, expected: &[WireCommitId]) {
        assert_eq!(batch.outcomes.len(), expected.len(), "确认数必须等于片段数");
        for (index, (id, _)) in batch.outcomes.iter().enumerate() {
            assert_eq!(*id, expected[index], "第 {index} 段身份错位");
            assert_eq!(
                batch
                    .outcomes
                    .iter()
                    .filter(|(other, _)| other == id)
                    .count(),
                1,
                "同一 commit_id 只能确认一次"
            );
        }
    }

    #[test]
    fn a_normal_key_write_confirms_every_segment_once() {
        let parts = [part(1, 1, "你", 0), part(1, 2, "好", 1)];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_once(&batch, &[parts[0].commit_id, parts[1].commit_id]);
        assert!(
            batch
                .outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Applied)
        );
        assert_eq!(batch.session, META.session);
        assert_eq!(batch.incarnation, META.incarnation);
        assert_eq!(batch.focus_epoch, META.focus_epoch);
        assert_eq!(batch.batch_id, META.batch_id);
    }

    #[test]
    fn a_candidate_pick_or_pending_reply_uses_the_same_mapping() {
        // 候选面板点选与待取回复最终都走同一份 Reply.commit_parts。
        let parts = [
            part(2, 10, "甲", 0),
            part(2, 11, "乙", 1),
            part(2, 12, "丙", 2),
        ];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_once(
            &batch,
            &[parts[0].commit_id, parts[1].commit_id, parts[2].commit_id],
        );
    }

    #[test]
    fn a_poll_commit_with_an_expired_guard_still_acknowledges_written_text() {
        // 过期 guard 只让 preedit 失效;已经取走的 commit 仍写进了文档。
        let parts = [part(3, 20, "天", 0)];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_eq!(
            batch.outcomes,
            [(parts[0].commit_id, WireWriteProof::Applied)]
        );
    }

    #[test]
    fn a_partial_commit_with_new_preedit_keeps_the_body_applied_when_preedit_fails() {
        // 正文 SetText 成功,随后新建 preedit 失败:正文绝不能变成 Failed。
        let parts = [part(4, 30, "气", 0)];
        let batch = batch(WriteExecution::BodyAppliedPreeditFailed, &parts);
        assert_eq!(batch.outcomes[0].1, WireWriteProof::Applied);
        assert_ne!(batch.outcomes[0].1, WireWriteProof::Failed);
        assert_ne!(batch.outcomes[0].1, WireWriteProof::Ambiguous);
    }

    #[test]
    fn a_focus_loss_settle_confirms_the_committed_text() {
        // 失焦落定只写 commit、不碰新输入框组句;写完就是 Applied。
        let parts = [part(5, 40, "走", 0)];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_eq!(
            batch.outcomes,
            [(parts[0].commit_id, WireWriteProof::Applied)]
        );
    }

    #[test]
    fn an_old_context_is_stale_and_never_applies_learning() {
        let parts = [part(6, 50, "旧", 0), part(6, 51, "窗", 1)];
        let batch = batch(WriteExecution::Stale, &parts);
        assert!(
            batch
                .outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Stale)
        );
    }

    #[test]
    fn request_failure_execution_failure_and_cancel_are_explicit() {
        let parts = [part(7, 60, "字", 0)];
        for (execution, expected) in [
            (WriteExecution::Failed, WireWriteProof::Failed),
            (WriteExecution::Cancelled, WireWriteProof::Cancelled),
            (WriteExecution::Ambiguous, WireWriteProof::Ambiguous),
            (
                WriteExecution::EndCompositionFailed,
                WireWriteProof::EndCompositionFailed,
            ),
        ] {
            let batch = batch(execution, &parts);
            assert_eq!(batch.outcomes[0].1, expected, "{execution:?}");
        }
    }

    #[test]
    fn partial_mapping_marks_only_the_exact_prefix_as_applied_partial() {
        let parts = [
            part(8, 70, "一", 0),
            part(8, 71, "二", 1),
            part(8, 72, "三", 2),
        ];
        let batch = batch(WriteExecution::AppliedPartial { exact: 2 }, &parts);
        assert_eq!(batch.outcomes[0].1, WireWriteProof::AppliedPartial);
        assert_eq!(batch.outcomes[1].1, WireWriteProof::AppliedPartial);
        assert_eq!(batch.outcomes[2].1, WireWriteProof::Ambiguous);
    }

    #[test]
    fn unassigned_or_missing_parts_produce_no_ack() {
        let unassigned = [CommitPart::unassigned("字", 0)];
        assert!(ack_batch(Some(META), &unassigned, WriteExecution::Complete).is_none());
        assert!(ack_batch(None, &[], WriteExecution::Complete).is_none());
        let assigned = [part(9, 80, "字", 0)];
        assert!(ack_batch(None, &assigned, WriteExecution::Complete).is_none());
        assert_eq!(assigned_count(&unassigned), 0);
        assert_eq!(assigned_count(&assigned), 1);
    }

    #[test]
    fn duplicate_ids_are_deduped_so_a_commit_is_confirmed_exactly_once() {
        let parts = [
            part(10, 90, "同", 0),
            part(10, 90, "同", 1),
            part(10, 91, "异", 2),
        ];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_eq!(batch.outcomes.len(), 2);
        assert_eq!(batch.outcomes[0].0, parts[0].commit_id);
        assert_eq!(batch.outcomes[1].0, parts[2].commit_id);
    }

    // -- ACK 队列 ----------------------------------------------------------

    fn ack(batch_id: u64) -> CommitAckBatch {
        CommitAckBatch {
            session: 1,
            incarnation: 2,
            focus_epoch: 3,
            batch_id,
            outcomes: vec![(
                WireCommitId {
                    instance: 4,
                    counter: 5,
                },
                WireWriteProof::Applied,
            )],
        }
    }

    #[test]
    fn ack_queue_is_bounded_ordered_and_drops_the_oldest_without_learning() {
        let mut queue = AckQueue::new(3);
        for id in 0..4 {
            queue.enqueue(ack(id), 0);
        }
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.dropped_total(), 1, "队满必须记一次不学");
        let taken = queue.take_fresh(0, ACK_FRESH_MS, MAX_PIGGYBACK_ACKS);
        assert_eq!(
            taken.iter().map(|batch| batch.batch_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "顺序必须从最老到最新"
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn duplicate_batches_are_never_sent_twice() {
        let mut queue = AckQueue::default();
        assert!(queue.enqueue(ack(7), 0).queued);
        let duplicate = queue.enqueue(ack(7), 1);
        assert!(duplicate.duplicate);
        assert_eq!(queue.duplicate_total(), 1);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn stale_acks_expire_as_unconfirmed_instead_of_being_applied_late() {
        let mut queue = AckQueue::default();
        queue.enqueue(ack(1), 100);
        assert!(
            queue
                .take_fresh(100 + ACK_FRESH_MS + 1, ACK_FRESH_MS, 8)
                .is_empty()
        );
        assert_eq!(queue.dropped_total(), 1);
    }

    #[test]
    fn continuous_input_keeps_the_ack_queue_bounded_and_ordered() {
        let mut queue = AckQueue::new(4);
        let mut rng = 0x2026_1216_1800_0001u64;
        let mut enqueued = 0u64;
        let mut sent = Vec::new();
        for round in 0..1_000u64 {
            if !splitmix64(&mut rng).is_multiple_of(3) {
                queue.enqueue(ack(round), round);
                enqueued += 1;
            } else {
                let taken = queue.take_fresh(round, ACK_FRESH_MS, 2);
                for batch in taken {
                    sent.push(batch.batch_id);
                }
            }
            assert!(queue.len() <= 4, "队列必须有界");
        }
        // 取出的顺序必须是入队顺序(可能有被顶掉的空洞,但绝不倒序)。
        assert!(
            sent.windows(2).all(|pair| pair[0] < pair[1]),
            "ACK 顺序被破坏"
        );
        let dropped = queue.dropped_total();
        assert_eq!(
            enqueued,
            sent.len() as u64 + queue.len() as u64 + dropped,
            "入队 = 已发 + 在队 + 丢弃(不学)"
        );
        assert!(dropped > 0, "持续输入/停顿应触发有界丢弃");
    }

    #[test]
    fn disconnect_drops_every_queued_ack_without_confirming_it() {
        let mut queue = AckQueue::default();
        queue.enqueue(ack(1), 0);
        queue.enqueue(ack(2), 0);
        assert_eq!(queue.clear(), 2);
        assert_eq!(queue.dropped_total(), 2);
        assert!(queue.is_empty());
    }

    // -- 统一封页代 --------------------------------------------------------

    fn reply(preedit: &str, commits: &[&str], publication: u64) -> Reply {
        let text = commits.concat();
        let mut reply = Reply {
            commits: commits.iter().map(|text| (*text).to_string()).collect(),
            preedit: preedit.to_string(),
            publication_revision: publication,
            candidates: vec!["甲".to_string(), "乙".to_string()],
            page: 0,
            page_size: 5,
            ..Reply::default()
        };
        reply.commit_parts = commits
            .iter()
            .enumerate()
            .map(|(index, part)| {
                CommitPart::new(
                    WireCommitId {
                        instance: 1,
                        counter: index as u64 + 1,
                    },
                    *part,
                    index as u32,
                )
            })
            .collect();
        if !text.is_empty() {
            reply.commit_batch = Some(CommitBatchMeta {
                session: 1,
                incarnation: 2,
                focus_epoch: 3,
                batch_id: 4,
            });
        }
        reply
    }

    fn page(reply: &Reply, input_revision: u64) -> PageIdentity {
        PageIdentity::from_reply(reply, 1, 2, 9, input_revision)
    }

    #[test]
    fn first_key_page_and_poll_share_one_seal_generation() {
        let mut seal = PageSeal::default();
        let first = reply("ni", &[], 10);
        assert!(PageDecision::Accept.applied());
        assert_eq!(PageDecision::Stale.reason(), "stale");
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        // 轮询 Sync 看到同一页:重复,不重绘。
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Duplicate);
        // 发布版本前进但内容相同:只推进版本,仍是重复。
        let newer = reply("ni", &[], 11);
        assert_eq!(seal.observe(page(&newer, 100)), PageDecision::Duplicate);
        // 旧发布版本倒写:拒绝。
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Stale);
        // 新按键 = 新输入代次:允许重新封口。
        assert_eq!(seal.observe(page(&newer, 101)), PageDecision::Accept);
        // 组句上屏后页结束,下一次重新封口。
        seal.end_page();
        assert_eq!(seal.observe(page(&newer, 101)), PageDecision::Accept);
        seal.clear();
        assert_eq!(seal.observe(page(&newer, 101)), PageDecision::Accept);
    }

    #[test]
    fn same_text_with_different_consumption_is_a_different_page() {
        let mut seal = PageSeal::default();
        let whole = reply("", &["你好"], 20);
        assert_eq!(seal.observe(page(&whole, 100)), PageDecision::Accept);
        let split = reply("", &["你", "好"], 20);
        assert_eq!(
            seal.observe(page(&split, 100)),
            PageDecision::Reorder,
            "同一文字不同消费跨度不得当成重复页"
        );
        let with_preedit = reply("ni", &["你好"], 20);
        assert_eq!(
            seal.observe(page(&with_preedit, 100)),
            PageDecision::Reorder,
            "动作类型变了也不是同一页"
        );
    }

    #[test]
    fn user_page_turn_is_a_new_intent_but_not_a_reason_to_redraw_old_pages() {
        let mut seal = PageSeal::default();
        let mut first = reply("ni", &[], 30);
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        first.page = 1;
        assert_eq!(
            seal.observe(page(&first, 100)),
            PageDecision::Stale,
            "页号变了但发布版本没前进:旧页"
        );
        first.publication_revision = 31;
        assert_eq!(
            seal.observe(page(&first, 100)),
            PageDecision::Accept,
            "用户翻页是新意图"
        );
    }

    #[test]
    fn reconnect_and_new_incarnation_start_a_fresh_seal() {
        let mut seal = PageSeal::default();
        let first = reply("ni", &[], 40);
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        let mut reconnected = first.clone();
        reconnected.commit_batch = Some(CommitBatchMeta {
            session: 1,
            incarnation: 9,
            focus_epoch: 3,
            batch_id: 4,
        });
        assert_eq!(seal.observe(page(&reconnected, 100)), PageDecision::Accept);
        assert_eq!(
            seal.observe(PageIdentity::from_reply(&first, 1, 10, 9, 100)),
            PageDecision::Accept,
            "客户端线程换了也重新封口"
        );
    }

    // -- 提交账本 ----------------------------------------------------------

    fn observe(
        ledger: &mut CommitLedger,
        id: u64,
        parts: &[CommitPart],
        text: &str,
    ) -> ObservedBatch {
        observe_at(ledger, id, parts, text, 0)
    }

    fn observe_at(
        ledger: &mut CommitLedger,
        id: u64,
        parts: &[CommitPart],
        text: &str,
        now_ms: u64,
    ) -> ObservedBatch {
        let meta = CommitBatchMeta {
            session: 11,
            incarnation: 3,
            focus_epoch: 5,
            batch_id: id,
        };
        ledger
            .observe(Some(meta), parts, text, 11, now_ms)
            .expect("应观察到批次")
    }

    #[test]
    fn pending_never_becomes_applied_before_the_edit_session_really_writes() {
        let mut ledger = CommitLedger::new();
        let parts = [part(1, 1, "你", 0), part(1, 2, "好", 1)];
        let observed = observe(&mut ledger, 1, &parts, "你好");
        assert_eq!(observed.gate, BatchGate::New);
        let token = observed.token.expect("新批次有 token");
        assert_eq!(ledger.claim(token), Claim::Ready);
        assert_eq!(
            ledger.state_of(parts[0].commit_id),
            Some(CommitState::Pending)
        );
        // 编辑会话失败:绝不能记 Applied。
        let ack = ledger
            .complete(token, WriteExecution::Failed)
            .expect("失败也要回证明");
        assert_eq!(
            ledger.state_of(parts[0].commit_id),
            Some(CommitState::FailedRetryable)
        );
        assert!(
            ack.outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Failed)
        );
        // 同批次再次出现:可重试,但不会重复确认已确认的片段。
        let retried = observe(&mut ledger, 1, &parts, "你好");
        assert_eq!(retried.gate, BatchGate::Retry);
        let token = retried.token.expect("重试有新 token");
        assert_eq!(ledger.claim(token), Claim::Ready);
        let ack = ledger
            .complete(token, WriteExecution::Complete)
            .expect("成功写回后确认");
        assert_eq!(
            ledger.state_of(parts[0].commit_id),
            Some(CommitState::Applied)
        );
        assert_eq!(ack.outcomes.len(), 2);
        // 再看到同批次:已应用,不得重复写。
        assert_eq!(
            observe(&mut ledger, 1, &parts, "你好").gate,
            BatchGate::AlreadyApplied
        );
    }

    #[test]
    fn a_stalled_pending_write_is_unresolved_and_never_rewritten() {
        let mut ledger = CommitLedger::new();
        let parts = [part(13, 1, "挂", 0)];
        let token = observe_at(&mut ledger, 13, &parts, "挂", 1_000)
            .token
            .expect("新批次有 token");
        assert_eq!(ledger.claim(token), Claim::Ready);
        // 窗口内:仍在途,不得起第二个写会话。
        assert_eq!(
            observe_at(&mut ledger, 13, &parts, "挂", 1_500).gate,
            BatchGate::InFlight
        );
        // 超过窗口仍没有任何回执:无法证明零写,只能判旧并回一次 Ambiguous,
        // 绝不允许整批重打。
        let stalled = observe_at(&mut ledger, 13, &parts, "挂", 1_000 + PENDING_RETRY_MS + 1);
        assert_eq!(stalled.gate, BatchGate::Rejected);
        assert_eq!(stalled.reason, "写后结果不明");
        let ack = stalled.ack.expect("未决批次要回一次无法核实证明");
        assert!(
            ack.outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Ambiguous)
        );
        assert_eq!(ledger.claim(token), Claim::Rejected);
        // 同一批次再来:已判旧,不重写、不重复回证明。
        let again = observe_at(&mut ledger, 13, &parts, "挂", 1_000 + PENDING_RETRY_MS + 2);
        assert_eq!(again.gate, BatchGate::Rejected);
        assert!(again.ack.is_none());
    }

    #[test]
    fn a_commit_is_confirmed_exactly_once_even_if_complete_runs_twice() {
        let mut ledger = CommitLedger::new();
        let parts = [part(2, 1, "甲", 0)];
        let token = observe(&mut ledger, 2, &parts, "甲").token.unwrap();
        assert!(ledger.complete(token, WriteExecution::Complete).is_some());
        assert!(
            ledger.complete(token, WriteExecution::Complete).is_none(),
            "同一批只能确认一次"
        );
        let (applied, rejected) = ledger.counters();
        assert_eq!((applied, rejected), (1, 0));
    }

    #[test]
    fn a_rejected_page_blocks_unseen_commits_in_the_same_batch() {
        let mut ledger = CommitLedger::new();
        let parts = [part(3, 1, "旧", 0), part(3, 2, "页", 1)];
        let token = observe(&mut ledger, 3, &parts, "旧页").token.unwrap();
        let ack = ledger
            .reject(token, WriteExecution::Stale)
            .expect("拒页要回旧证明");
        assert!(
            ack.outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Stale)
        );
        assert_eq!(ledger.claim(token), Claim::Rejected);
        assert_eq!(
            ledger.state_of(parts[1].commit_id),
            Some(CommitState::RejectedStale)
        );
        assert_eq!(
            observe(&mut ledger, 3, &parts, "旧页").gate,
            BatchGate::Rejected
        );
        assert!(
            ledger.reject(token, WriteExecution::Stale).is_none(),
            "已回过的旧证明不得重复回"
        );
    }

    #[test]
    fn a_zero_write_cancel_can_retry_but_a_stale_rejection_cannot() {
        let mut ledger = CommitLedger::new();
        let parts = [part(4, 1, "字", 0)];
        let token = observe(&mut ledger, 4, &parts, "字").token.unwrap();
        // 请求在 SetText 之前被取消:确定零写,同批可重试。
        ledger.complete(token, WriteExecution::Cancelled);
        assert_eq!(ledger.claim(token), Claim::Unknown);
        let retry = observe(&mut ledger, 4, &parts, "字");
        assert_eq!(retry.gate, BatchGate::Retry);
        let token = retry.token.expect("零写重试有 token");
        assert_eq!(ledger.claim(token), Claim::Ready);
        assert!(ledger.complete(token, WriteExecution::Complete).is_some());
        // 已写入后:同批不得重写。
        assert_eq!(
            observe(&mut ledger, 4, &parts, "字").gate,
            BatchGate::AlreadyApplied
        );
        // 判旧的批次永远不再重试。
        let stale_parts = [part(4, 2, "旧", 0)];
        let token = observe(&mut ledger, 5, &stale_parts, "旧").token.unwrap();
        ledger.complete(token, WriteExecution::Stale);
        assert_eq!(ledger.claim(token), Claim::Rejected);
        assert_eq!(
            observe(&mut ledger, 5, &stale_parts, "旧").gate,
            BatchGate::Rejected
        );
    }

    #[test]
    fn end_composition_failure_is_applied_once_and_never_retried() {
        let mut ledger = CommitLedger::new();
        let parts = [part(14, 1, "合", 0)];
        let token = observe(&mut ledger, 14, &parts, "合").token.unwrap();
        let ack = ledger
            .complete(token, WriteExecution::EndCompositionFailed)
            .expect("收组句失败也要回证明");
        assert_eq!(ack.outcomes[0].1, WireWriteProof::EndCompositionFailed);
        assert_eq!(
            ledger.state_of(parts[0].commit_id),
            Some(CommitState::Applied),
            "正文已经写入,不能退回可重试"
        );
        assert_eq!(
            observe(&mut ledger, 14, &parts, "合").gate,
            BatchGate::AlreadyApplied
        );
    }

    #[test]
    fn partial_or_ambiguous_write_is_never_rewritten_as_a_whole_batch() {
        let mut ledger = CommitLedger::new();
        let parts = [part(15, 1, "半", 0), part(15, 2, "批", 1)];
        let token = observe(&mut ledger, 15, &parts, "半批").token.unwrap();
        let ack = ledger
            .complete(token, WriteExecution::AppliedPartial { exact: 1 })
            .expect("部分写入也要回证明");
        assert_eq!(ack.outcomes[0].1, WireWriteProof::AppliedPartial);
        assert_eq!(ack.outcomes[1].1, WireWriteProof::Ambiguous);
        assert_eq!(
            ledger.state_of(parts[1].commit_id),
            Some(CommitState::PartialApplied)
        );
        let again = observe(&mut ledger, 15, &parts, "半批");
        assert_eq!(again.gate, BatchGate::AlreadyApplied);
        assert_eq!(again.reason, "同批次部分已写");
        assert!(again.token.is_none());
    }

    #[test]
    fn an_inflight_batch_is_never_written_twice() {
        let mut ledger = CommitLedger::new();
        let parts = [part(5, 1, "在", 0)];
        let token = observe(&mut ledger, 5, &parts, "在").token.unwrap();
        assert_eq!(ledger.claim(token), Claim::Ready);
        // 同一批次在编辑会话执行前又被轮询看到:不得起第二个写会话。
        assert_eq!(
            observe(&mut ledger, 5, &parts, "在").gate,
            BatchGate::InFlight
        );
    }

    #[test]
    fn same_text_with_different_ids_is_two_independent_commits() {
        let mut ledger = CommitLedger::new();
        let first = [part(6, 1, "同", 0)];
        let second = [part(6, 2, "同", 0)];
        let a = observe(&mut ledger, 6, &first, "同").token.unwrap();
        let b = observe(&mut ledger, 7, &second, "同").token.unwrap();
        assert_ne!(a, b);
        assert_eq!(ledger.claim(a), Claim::Ready);
        assert_eq!(ledger.claim(b), Claim::Ready);
    }

    #[test]
    fn a_rejected_batch_is_acknowledged_exactly_once() {
        let mut ledger = CommitLedger::new();
        // 先建立当前实例代 9。
        let fresh = [part(12, 1, "新", 0)];
        let meta = CommitBatchMeta {
            session: 11,
            incarnation: 9,
            focus_epoch: 9,
            batch_id: 1,
        };
        assert_eq!(
            ledger
                .observe(Some(meta), &fresh, "新", 11, 0)
                .unwrap()
                .gate,
            BatchGate::New
        );
        // 旧实例的批次:首次观察回一次 Stale,重复观察绝不重复回。
        let old = [part(12, 2, "旧", 0)];
        let old_meta = CommitBatchMeta {
            incarnation: 3,
            batch_id: 2,
            ..meta
        };
        let first = ledger.observe(Some(old_meta), &old, "旧", 11, 0).unwrap();
        assert_eq!(first.gate, BatchGate::Rejected);
        let ack = first.ack.expect("首次判旧要回证明");
        assert!(
            ack.outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Stale)
        );
        let second = ledger.observe(Some(old_meta), &old, "旧", 11, 0).unwrap();
        assert_eq!(second.gate, BatchGate::Rejected);
        assert!(second.ack.is_none(), "同一旧批次不得重复回证明");
        // 范围不一致同样只回一次 Ambiguous。
        let broken = [part(12, 3, "一", 0), part(12, 4, "二", 1)];
        let broken_meta = CommitBatchMeta {
            batch_id: 3,
            ..meta
        };
        let first = ledger
            .observe(Some(broken_meta), &broken, "一二三", 11, 0)
            .unwrap();
        assert_eq!(first.reason, "写入范围不一致");
        assert!(first.ack.is_some());
        assert!(
            ledger
                .observe(Some(broken_meta), &broken, "一二三", 11, 0)
                .unwrap()
                .ack
                .is_none(),
            "范围不一致的旧证明也只能回一次"
        );
    }

    #[test]
    fn a_range_mismatch_is_explicit_and_never_learns() {
        let mut ledger = CommitLedger::new();
        let parts = [part(7, 1, "你", 0), part(7, 2, "好", 1)];
        let observed = observe(&mut ledger, 8, &parts, "你好吗");
        assert_eq!(observed.gate, BatchGate::Rejected);
        assert_eq!(observed.reason, "写入范围不一致");
        assert!(
            observed.text_safe,
            "范围映射不一致时文字本身仍可上屏,只是不学习"
        );
        let ack = observed.ack.expect("范围不一致要显式回旧证明");
        assert!(
            ack.outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Ambiguous)
        );
    }

    #[test]
    fn old_session_instances_and_focus_epochs_are_rejected() {
        let mut ledger = CommitLedger::new();
        let parts = [part(8, 1, "新", 0)];
        let meta = CommitBatchMeta {
            session: 11,
            incarnation: 9,
            focus_epoch: 9,
            batch_id: 1,
        };
        assert_eq!(
            ledger
                .observe(Some(meta), &parts, "新", 11, 0)
                .unwrap()
                .gate,
            BatchGate::New
        );
        let old_instance = CommitBatchMeta {
            incarnation: 3,
            ..meta
        };
        let observed = ledger
            .observe(Some(old_instance), &parts, "新", 11, 0)
            .unwrap();
        assert_eq!(observed.gate, BatchGate::Rejected);
        assert_eq!(observed.reason, "会话实例过期");
        assert!(!observed.text_safe, "旧实例的正文不得写入");
        let old_focus = CommitBatchMeta {
            focus_epoch: 4,
            batch_id: 2,
            ..meta
        };
        let observed = ledger
            .observe(Some(old_focus), &parts, "新", 11, 0)
            .unwrap();
        assert_eq!(observed.gate, BatchGate::Rejected);
        assert_eq!(observed.reason, "焦点代过期");
        // 别的会话号根本不许写。
        let foreign = CommitBatchMeta {
            session: 99,
            batch_id: 3,
            ..meta
        };
        assert_eq!(
            ledger
                .observe(Some(foreign), &parts, "新", 11, 0)
                .unwrap()
                .reason,
            "会话不一致"
        );
    }

    #[test]
    fn the_ledger_stays_bounded_under_a_long_storm() {
        let mut ledger = CommitLedger::new();
        for id in 0..600u64 {
            let parts = [part(9, id + 1, "字", 0)];
            let observed = observe(&mut ledger, id, &parts, "字");
            if let Some(token) = observed.token {
                ledger.complete(token, WriteExecution::Complete);
            }
            assert!(
                ledger.entry_count() <= MAX_LEDGER_ENTRIES,
                "账本必须保持有界"
            );
        }
    }

    // -- 锚点与消费分类 ----------------------------------------------------

    fn anchor() -> WriteAnchor {
        WriteAnchor {
            session: 1,
            batch_session: 1,
            incarnation: 2,
            batch_incarnation: 2,
            known_incarnation: 2,
            focus_epoch: 3,
            batch_focus_epoch: 3,
            context: 100,
            live_context: Some(100),
            allow_stale_context: false,
            expected_utf16: 2,
            actual_utf16: 2,
        }
    }

    #[test]
    fn write_anchor_checks_session_instance_focus_context_and_range() {
        assert_eq!(validate_anchor(&anchor()), AnchorVerdict::Ready);
        let mut stale = anchor();
        stale.batch_session = 2;
        assert_eq!(validate_anchor(&stale), AnchorVerdict::Stale("会话不一致"));
        let mut wrong_instance = anchor();
        wrong_instance.batch_incarnation = 5;
        assert_eq!(
            validate_anchor(&wrong_instance),
            AnchorVerdict::Stale("会话实例代不一致")
        );
        let mut old_instance = anchor();
        old_instance.incarnation = 1;
        old_instance.batch_incarnation = 1;
        assert_eq!(
            validate_anchor(&old_instance),
            AnchorVerdict::Stale("会话实例代过期")
        );
        let mut wrong_focus = anchor();
        wrong_focus.batch_focus_epoch = 4;
        assert_eq!(
            validate_anchor(&wrong_focus),
            AnchorVerdict::Stale("焦点代不一致")
        );
        let mut switched = anchor();
        switched.live_context = Some(200);
        assert_eq!(
            validate_anchor(&switched),
            AnchorVerdict::Stale("文档锚点已切换")
        );
        switched.allow_stale_context = true;
        assert_eq!(validate_anchor(&switched), AnchorVerdict::Ready);
        let mut range = anchor();
        range.actual_utf16 = 3;
        assert_eq!(validate_anchor(&range), AnchorVerdict::RangeMismatch);
    }

    #[test]
    fn request_fate_separates_unconsumed_from_consumed_unverified() {
        assert_eq!(
            classify_request_fate(Some(12), 12, true),
            RequestFate::Confirmed
        );
        assert_eq!(
            classify_request_fate(Some(12), 12, false),
            RequestFate::ConsumedUnverified
        );
        assert_eq!(
            classify_request_fate(Some(5), 12, false),
            RequestFate::NotConsumed
        );
        assert_eq!(
            classify_request_fate(None, 12, false),
            RequestFate::NotConsumed
        );
        assert!(RequestFate::ConsumedUnverified.blocks_passthrough());
        assert!(!RequestFate::NotConsumed.blocks_passthrough());
        assert!(!RequestFate::Confirmed.blocks_passthrough());
    }

    #[test]
    fn old_incarnation_pages_never_overwrite_a_newer_seal() {
        let mut seal = PageSeal::default();
        let first = reply("ni", &[], 60);
        assert_eq!(
            seal.observe(PageIdentity::from_reply(&first, 1, 5, 9, 100)),
            PageDecision::Accept
        );
        // 旧服务实例的迟到页:即使输入代次相同也不得倒写。
        assert_eq!(
            seal.observe(PageIdentity::from_reply(&first, 1, 3, 9, 100)),
            PageDecision::Stale
        );
        // 新服务实例(更高实例代)才允许重新封口。
        assert_eq!(
            seal.observe(PageIdentity::from_reply(&first, 1, 6, 9, 100)),
            PageDecision::Accept
        );
    }

    #[test]
    fn a_duplicate_page_never_blocks_a_retry_of_a_failed_commit() {
        // 重复页只说明候选没变,不代表上次写回成功;账本仍须允许重试。
        let mut ledger = CommitLedger::new();
        let parts = [part(11, 1, "重", 0)];
        let token = observe(&mut ledger, 11, &parts, "重").token.unwrap();
        ledger.complete(token, WriteExecution::Failed);
        let retry = observe(&mut ledger, 11, &parts, "重");
        assert_eq!(retry.gate, BatchGate::Retry);
        let token = retry.token.unwrap();
        assert_eq!(ledger.claim(token), Claim::Ready);
        assert!(ledger.complete(token, WriteExecution::Complete).is_some());
        assert_eq!(
            observe(&mut ledger, 11, &parts, "重").gate,
            BatchGate::AlreadyApplied
        );
    }

    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// 10,000 轮乱序:同一批次绝不重复晋升 `Applied`,被拒页的未见提交绝不允许
    /// 之后写进文档;每个 `Applied` 证明恰好出现一次。
    #[test]
    fn random_page_and_commit_interleavings_never_double_apply_or_write_a_rejected_page() {
        let mut seal = PageSeal::default();
        let mut ledger = CommitLedger::new();
        let mut rng = 0x5EED_2026_1216_1801u64;
        let mut applied_acks: Vec<(WireCommitId, usize)> = Vec::new();
        let mut rejected = 0usize;
        let mut retried = 0usize;
        for round in 0..10_000u64 {
            let id = splitmix64(&mut rng) % 128;
            // 每一轮都是一次新意图(按键/用户翻页);偶尔让发布版本倒退,
            // 模拟迟到旧页。这样接受与拒收两条路都会被覆盖。
            let input_revision = round;
            let mut publication = round;
            if splitmix64(&mut rng).is_multiple_of(11) {
                publication = publication.saturating_sub(3);
            }
            let mut page_reply = reply("ni", &[], publication);
            page_reply.commit_batch = Some(CommitBatchMeta {
                session: 11,
                incarnation: 3,
                focus_epoch: 5,
                batch_id: id,
            });
            let parts = [part(20, id + 1, "字", 0)];
            page_reply.commits = vec!["字".to_string()];
            page_reply.commit_parts = parts.to_vec();
            let decision = seal.observe(PageIdentity::from_reply(
                &page_reply,
                11,
                3,
                9,
                input_revision,
            ));
            let observed = ledger
                .observe(
                    Some(CommitBatchMeta {
                        session: 11,
                        incarnation: 3,
                        focus_epoch: 5,
                        batch_id: id,
                    }),
                    &parts,
                    "字",
                    11,
                    round,
                )
                .expect("批次应被观察");
            match decision {
                PageDecision::Stale | PageDecision::Reorder => {
                    if let Some(token) = observed.token {
                        assert_eq!(ledger.claim(token), Claim::Ready);
                        ledger.reject(token, WriteExecution::Stale);
                        assert_eq!(ledger.claim(token), Claim::Rejected);
                        rejected += 1;
                    }
                }
                PageDecision::Accept | PageDecision::Duplicate => match observed.gate {
                    BatchGate::New | BatchGate::Retry => {
                        let token = observed.token.expect("可写批次有 token");
                        if splitmix64(&mut rng).is_multiple_of(3) {
                            // 编辑会话失败:不得记 Applied。
                            ledger.complete(token, WriteExecution::Failed);
                            retried += 1;
                        } else {
                            let ack = ledger
                                .complete(token, WriteExecution::Complete)
                                .expect("成功写回应确认");
                            for (commit_id, proof) in ack.outcomes {
                                if proof == WireWriteProof::Applied {
                                    let count = applied_acks
                                        .iter_mut()
                                        .find(|(id, _)| *id == commit_id)
                                        .map(|(_, count)| count);
                                    if let Some(count) = count {
                                        *count += 1;
                                    } else {
                                        applied_acks.push((commit_id, 1));
                                    }
                                }
                            }
                        }
                    }
                    BatchGate::InFlight | BatchGate::AlreadyApplied | BatchGate::Rejected => {}
                },
            }
        }
        assert!(rejected > 0 && retried > 0);
        for (id, count) in &applied_acks {
            assert_eq!(*count, 1, "{id:?} 被 Applied 确认了 {count} 次");
        }
        assert!(
            applied_acks.len() >= 100,
            "样本不足: {}",
            applied_acks.len()
        );
    }

    #[test]
    fn page_identity_distinguishes_same_text_different_batches() {
        let mut first = reply("", &["好"], 50);
        let mut second = reply("", &["好"], 50);
        second.commit_batch = Some(CommitBatchMeta {
            session: 1,
            incarnation: 2,
            focus_epoch: 3,
            batch_id: 99,
        });
        assert_ne!(page(&first, 1), page(&second, 1));
        first.commit_parts.clear();
        assert_ne!(page(&first, 1), page(&second, 1));
    }

    // -- 回调截止与统一验票 ------------------------------------------------

    fn ticket(kind: CallbackKind, epoch: u64, seq: u64) -> CallbackTicket {
        CallbackTicket {
            seq,
            connection: 7,
            kind,
            epoch,
            revision: 3,
            started_ms: 1_000,
            deadline_ms: 1_250,
        }
    }

    fn local_view() -> LocalView {
        LocalView {
            connection: 7,
            instance: 2,
            focus_epoch: 5,
            input_epoch: 3,
            document: Some(100),
            document_alive: true,
            authorized: true,
            privacy: lueying_protocol::WirePrivacyState::Normal,
        }
    }

    fn reply_view() -> ReplyView {
        ReplyView {
            instance: 2,
            focus_epoch: 5,
            publication_revision: 9,
            batch: None,
            commits: 1,
            preedit_len: 0,
        }
    }

    #[test]
    fn first_callback_creates_one_absolute_deadline_and_later_budgets_only_tighten_it() {
        let mut clock = CallbackClock::begin(CallbackKind::Key, 1_000, 4, 7, 250);
        let first = clock.ticket(1_000, 250);
        assert_eq!(first.deadline_ms, 1_250);
        assert_eq!(first.remaining_ms(1_240), 10);
        // 同链的 Settle 复用,且新预算不能把截止往后推。
        let settle = clock.ticket(1_010, 300);
        assert_eq!(settle.deadline_ms, 1_250);
        assert_eq!(settle.seq, 2);
        // Sync 是新链:重建自己的截止。
        let mut sync = CallbackClock::begin(CallbackKind::Sync, 2_000, 4, 8, 300);
        let sync_ticket = sync.ticket(2_000, 300);
        assert_eq!(sync_ticket.deadline_ms, 2_300);
        assert!(!clock.expired(1_249));
        assert!(clock.expired(1_250));
        assert!(clock.reusable(CallbackKind::Settle, 1_010, 4, 7));
        assert!(!clock.reusable(CallbackKind::Settle, 1_260, 4, 7));
        assert!(!clock.reusable(CallbackKind::Settle, 1_010, 4, 8));
    }

    #[test]
    fn unified_reply_verification_rejects_wrong_connection_instance_seq_focus_and_privacy() {
        let base = reply_view();
        let good = ticket(CallbackKind::Key, 3, 10);
        assert_eq!(
            verify_reply(
                &good,
                10,
                9,
                &local_view(),
                &base,
                ActionTableVerdict::Complete
            ),
            ReplyVerdict::Accept
        );
        // 连接代不一致。
        let mut wrong_connection = local_view();
        wrong_connection.connection = 8;
        assert!(matches!(
            verify_reply(
                &good,
                10,
                9,
                &wrong_connection,
                &base,
                ActionTableVerdict::Complete
            ),
            ReplyVerdict::Reject(scope) if scope.reason == "连接代不一致"
        ));
        // 序号倒流/重放。
        assert!(matches!(
            verify_reply(&good, 9, 10, &local_view(), &base, ActionTableVerdict::Complete),
            ReplyVerdict::Reject(scope) if scope.reason == "请求序号倒流"
        ));
        // 实例代不一致。
        let mut wrong_instance = base;
        wrong_instance.instance = 1;
        assert!(matches!(
            verify_reply(
                &good,
                10,
                9,
                &local_view(),
                &wrong_instance,
                ActionTableVerdict::Complete
            ),
            ReplyVerdict::Reject(scope) if scope.reason == "会话实例代不一致"
        ));
        // 焦点代不一致。
        let mut wrong_focus = base;
        wrong_focus.focus_epoch = 4;
        assert!(matches!(
            verify_reply(
                &good,
                10,
                9,
                &local_view(),
                &wrong_focus,
                ActionTableVerdict::Complete
            ),
            ReplyVerdict::Reject(scope) if scope.reason == "焦点代不一致"
        ));
        // 未授权/私密范围:同时拒 UI、preedit 与提交。
        let mut unauthorized = local_view();
        unauthorized.authorized = false;
        let verdict = verify_reply(
            &good,
            10,
            9,
            &unauthorized,
            &base,
            ActionTableVerdict::Complete,
        );
        assert!(
            matches!(verdict, ReplyVerdict::Reject(scope) if scope.ui && scope.preedit && scope.commits)
        );
        let mut private = local_view();
        private.privacy = lueying_protocol::WirePrivacyState::Private;
        assert!(matches!(
            verify_reply(
                &good,
                10,
                9,
                &private,
                &base,
                ActionTableVerdict::Complete
            ),
            ReplyVerdict::Reject(scope) if scope.reason == "私密范围"
        ));
        // 回调代已切换。
        let mut switched = local_view();
        switched.input_epoch = 4;
        assert!(matches!(
            verify_reply(
                &good,
                10,
                9,
                &switched,
                &base,
                ActionTableVerdict::Complete
            ),
            ReplyVerdict::Reject(scope) if scope.reason == "回调代已切换"
        ));
    }

    #[test]
    fn action_table_must_be_complete_and_ordered() {
        let mut good = reply("ni", &["你"], 10);
        assert_eq!(validate_action_table(&good), ActionTableVerdict::Complete);
        let mut reordered = good.clone();
        reordered.commit_parts[0].ordinal = 1;
        assert!(matches!(
            validate_action_table(&reordered),
            ActionTableVerdict::Invalid("片段序号错位")
        ));
        let mut missing = good.clone();
        missing.commit_parts.clear();
        assert_eq!(
            validate_action_table(&missing),
            ActionTableVerdict::Invalid("片段数量不一致")
        );
        let mut span = good.clone();
        span.commit_parts[0].utf16_len = 9;
        assert_eq!(
            validate_action_table(&span),
            ActionTableVerdict::Invalid("片段跨度不一致")
        );
        let mut passthrough = good.clone();
        passthrough.passthrough = true;
        assert!(matches!(
            validate_action_table(&passthrough),
            ActionTableVerdict::Invalid("直通页携带正文")
        ));
        good.candidates.clear();
        assert_eq!(validate_action_table(&good), ActionTableVerdict::Complete);
        let empty = Reply {
            passthrough: true,
            ..Default::default()
        };
        assert_eq!(validate_action_table(&empty), ActionTableVerdict::Empty);
    }

    #[test]
    fn same_length_replacement_is_a_new_page_not_a_duplicate() {
        let mut seal = PageSeal::default();
        let first = reply("", &["甲乙"], 70);
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        let replaced = reply("", &["丙丁"], 71);
        assert_eq!(replaced.commits[0].encode_utf16().count(), 2);
        assert_eq!(
            seal.observe(page(&replaced, 100)),
            PageDecision::Reorder,
            "相同长度替换不是重复页"
        );
        // 内容真的变了且发布版本前进、输入代次也前进:允许新页。
        assert_eq!(seal.observe(page(&replaced, 101)), PageDecision::Accept);
    }

    #[test]
    fn page_turn_back_is_stale_even_when_the_reply_is_a_returning_old_page() {
        let mut seal = PageSeal::default();
        let mut first = reply("ni", &[], 80);
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        first.page = 1;
        first.publication_revision = 81;
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        first.page = 0;
        assert_eq!(
            seal.observe(page(&first, 100)),
            PageDecision::Stale,
            "翻回旧页不得倒写"
        );
    }

    // -- 编辑捕获与重验 ----------------------------------------------------

    fn capture() -> EditCapture {
        EditCapture {
            document: 100,
            context_epoch: 3,
            revision: 7,
            composition: Some(50),
            composition_context: Some(100),
            preedit: "ni".to_string(),
            commit_utf16: 2,
            parts: PartOrder::capture(&[part(1, 1, "你", 0), part(1, 2, "好", 1)]),
            allow_stale: false,
        }
    }

    fn live() -> EditLive {
        EditLive {
            document: 100,
            context_epoch: 3,
            revision: 7,
            composition: Some(50),
            composition_context: Some(100),
            without_read: false,
            composition_text_ok: Some(true),
            selection_empty: None,
            document_is_current: true,
        }
    }

    #[test]
    fn no_read_allows_inline_updates_and_commit_only_on_the_same_live_composition() {
        let parts = [part(1, 1, "你", 0), part(1, 2, "好", 1)];
        let current = EditLive {
            without_read: true,
            composition_text_ok: None,
            ..live()
        };
        let verify = |v| verify_edit(&capture(), &v, &parts, Some("你好"));
        assert_eq!(verify(current), EditVerdict::ready());
        assert!(
            !verify(EditLive {
                without_read: false,
                ..current
            })
            .write_preedit
        );
        for stale in [
            EditLive {
                revision: 8,
                ..current
            },
            EditLive {
                composition: None,
                ..current
            },
            EditLive {
                composition_context: Some(101),
                ..current
            },
            EditLive {
                document_is_current: false,
                ..current
            },
            EditLive {
                context_epoch: 4,
                ..current
            },
        ] {
            assert!(verify(stale).rejected());
        }
    }

    #[test]
    fn edit_revalidation_checks_document_epoch_composition_and_full_part_order() {
        let parts = [part(1, 1, "你", 0), part(1, 2, "好", 1)];
        let verdict = verify_edit(&capture(), &live(), &parts, Some("你好"));
        assert_eq!(verdict, EditVerdict::ready());
        let mut wrong_doc = live();
        wrong_doc.document = 200;
        assert_eq!(
            verify_edit(&capture(), &wrong_doc, &parts, Some("你好")),
            EditVerdict::stale("文档已切换")
        );
        let mut wrong_epoch = live();
        wrong_epoch.context_epoch = 4;
        assert_eq!(
            verify_edit(&capture(), &wrong_epoch, &parts, Some("你好")),
            EditVerdict::stale("焦点代已切换")
        );
        let mut wrong_composition = live();
        wrong_composition.composition = Some(51);
        assert_eq!(
            verify_edit(&capture(), &wrong_composition, &parts, Some("你好")),
            EditVerdict::stale("组句已切换")
        );
        // 片段顺序/身份对不上:拒绝整批,绝不写。
        let swapped = [part(1, 2, "你", 0), part(1, 1, "好", 1)];
        let verdict = verify_edit(&capture(), &live(), &swapped, Some("你好"));
        assert!(verdict.rejected());
        assert_eq!(verdict.execution, Some(WriteExecution::Ambiguous));
        // 少一段/多一截都不行。
        let short = [part(1, 1, "你", 0)];
        assert!(verify_edit(&capture(), &live(), &short, Some("你好")).rejected());
        // 插入路径选区被改:拒绝。
        let mut insert = capture();
        insert.composition = None;
        insert.composition_context = None;
        let mut moved = live();
        moved.composition = None;
        moved.composition_context = None;
        moved.selection_empty = Some(false);
        // 修订未变:非空选区是替换目标,允许落点。
        assert!(verify_edit(&insert, &moved, &parts, Some("你好")).write_commit);
        // 输入代次也变了:落点不再可核实。
        moved.revision = 8;
        assert_eq!(
            verify_edit(&insert, &moved, &parts, Some("你好")),
            EditVerdict::stale("选区已随新输入改变")
        );
        // 输入代次前进:只落 commit,不写旧 preedit。
        let mut later = live();
        later.revision = 8;
        let verdict = verify_edit(&capture(), &later, &parts, Some("你好"));
        assert!(verdict.write_commit);
        assert!(!verdict.write_preedit);
        // 组句正文被宿主改:只上屏不写 preedit。
        let mut changed = live();
        changed.composition_text_ok = Some(false);
        let verdict = verify_edit(&capture(), &changed, &parts, Some("你好"));
        assert!(verdict.write_commit && !verdict.write_preedit);
        // 失焦落定允许目标文档已不是当前焦点,但仍要求文档句柄一致。
        let mut stale = capture();
        stale.allow_stale = true;
        let mut old = live();
        old.document_is_current = false;
        assert!(verify_edit(&stale, &old, &parts, Some("你好")).write_commit);
        old.document = 200;
        assert!(verify_edit(&stale, &old, &parts, Some("你好")).rejected());
    }

    // -- Uncertain 待核本 --------------------------------------------------

    #[test]
    fn uncertain_is_confirmed_by_receipt_or_left_unresolved_without_evidence() {
        let mut book = UncertainBook::default();
        assert!(book.note(10, 2, 5, 100, CallbackKind::Sync));
        assert!(book.blocking());
        assert_eq!(
            book.settle(10, Receipt::Applied, 2, 5, true),
            Resolution::Confirmed
        );
        assert_eq!(book.counters(), (1, 0, 0, 0));
        assert!(!book.blocking());

        assert!(book.note(11, 2, 5, 100, CallbackKind::Sync));
        // 确认未应用 + 原文档仍活:允许补交一次。
        assert_eq!(
            book.settle(
                11,
                Receipt::NotApplied {
                    document_alive: true
                },
                2,
                5,
                true
            ),
            Resolution::Resubmitted
        );
        assert!(book.blocking());
        book.confirm(11);
        assert_eq!(book.counters(), (2, 0, 1, 0));
        assert!(!book.blocking());

        assert!(book.note(12, 2, 5, 100, CallbackKind::Key));
        assert_eq!(
            book.settle(12, Receipt::SubmittedUnknown, 2, 5, true),
            Resolution::Unresolved("无可核实回执")
        );
        assert_eq!(
            book.settle(12, Receipt::Applied, 2, 5, true),
            Resolution::AlreadySettled
        );
        assert_eq!(book.counters(), (2, 1, 1, 0));

        // 无证据/旧代/文档失效都留失败分母,绝不报成功。
        assert!(book.note(13, 2, 5, 100, CallbackKind::Key));
        assert_eq!(
            book.settle(13, Receipt::Missing, 2, 5, true),
            Resolution::Unresolved("无可核实回执")
        );
        assert!(book.note(14, 2, 5, 100, CallbackKind::Key));
        assert_eq!(
            book.settle(14, Receipt::Applied, 1, 5, true),
            Resolution::Unresolved("旧代次无证据")
        );
        assert!(book.note(15, 2, 5, 100, CallbackKind::Sync));
        assert_eq!(
            book.settle(
                15,
                Receipt::NotApplied {
                    document_alive: true
                },
                2,
                5,
                false
            ),
            Resolution::Unresolved("原文档已失效")
        );
        assert_eq!(book.counters().1, 4);
        // 补交只能一次:第二次 NotApplied 直接失败。
        assert!(book.note(16, 2, 5, 100, CallbackKind::Sync));
        assert_eq!(
            book.settle(
                16,
                Receipt::NotApplied {
                    document_alive: true
                },
                2,
                5,
                true
            ),
            Resolution::Resubmitted
        );
        assert_eq!(book.abandon("focus"), 1);
        assert_eq!(book.counters().1, 5);
        assert!(!book.blocking());
    }

    #[test]
    fn reentry_gate_allows_only_one_nested_key_callback() {
        let mut gate = ReentryGate::default();
        assert!(!gate.active());
        assert!(gate.enter());
        assert!(gate.active());
        // 重入:拒绝,且不再增加深度。
        assert!(!gate.enter());
        gate.leave();
        assert!(!gate.active());
        assert!(gate.enter(), "离开后必须能重新进入");
        gate.leave();
    }

    // -- 同页同批同文档写回总验收 ------------------------------------------

    fn batch_meta(id: u64) -> CommitBatchMeta {
        CommitBatchMeta {
            session: 11,
            incarnation: 2,
            focus_epoch: 5,
            batch_id: id,
        }
    }

    fn ledger_observe(
        ledger: &mut CommitLedger,
        id: u64,
        parts: &[CommitPart],
        text: &str,
    ) -> ObservedBatch {
        ledger
            .observe(Some(batch_meta(id)), parts, text, 11, 0)
            .expect("应观察到批次")
    }

    #[test]
    fn end_to_end_same_page_same_batch_same_document_never_duplicates_or_writes_wrong_doc() {
        let mut seal = PageSeal::default();
        let mut ledger = CommitLedger::new();
        let mut applied: Vec<(WireCommitId, usize)> = Vec::new();
        let mut applied_batches = 0usize;
        let mut rejected_batches = 0usize;

        let record = |ack: Option<CommitAckBatch>, applied: &mut Vec<(WireCommitId, usize)>| {
            if let Some(ack) = ack {
                for (id, proof) in ack.outcomes {
                    if proof == WireWriteProof::Applied {
                        match applied.iter_mut().find(|(known, _)| *known == id) {
                            Some((_, count)) => *count += 1,
                            None => applied.push((id, 1)),
                        }
                    }
                }
            }
        };

        // 1) 首键页与本批:写一次、确认一次。
        let parts1 = [part(30, 1, "你", 0), part(30, 2, "好", 1)];
        let mut page1 = reply("ni", &["你", "好"], 100);
        page1.commit_batch = Some(batch_meta(1));
        page1.commit_parts = parts1.to_vec();
        assert_eq!(seal.observe(page(&page1, 1)), PageDecision::Accept);
        let observed = ledger_observe(&mut ledger, 1, &parts1, "你好");
        assert_eq!(observed.gate, BatchGate::New);
        let token = observed.token.unwrap();
        assert_eq!(ledger.claim(token), Claim::Ready);
        let ack = ledger.complete(token, WriteExecution::Complete);
        applied_batches += 1;
        record(ack, &mut applied);
        // 同页重复 + 同批重复:不得写第二遍。
        assert_eq!(seal.observe(page(&page1, 1)), PageDecision::Duplicate);
        let again = ledger_observe(&mut ledger, 1, &parts1, "你好");
        assert_eq!(again.gate, BatchGate::AlreadyApplied);
        assert!(again.token.is_none());
        // 重复页携新批:账本判旧,绝不提交。
        let parts_new = [part(30, 3, "新", 0)];
        let mut dup_new = reply("", &["新"], 100);
        dup_new.commit_batch = Some(batch_meta(2));
        dup_new.commit_parts = parts_new.to_vec();
        assert_eq!(seal.observe(page(&dup_new, 1)), PageDecision::Reorder);
        let observed = ledger_observe(&mut ledger, 2, &parts_new, "新");
        let token = observed.token.unwrap();
        let ack = ledger.reject(token, WriteExecution::Stale);
        rejected_batches += 1;
        record(ack, &mut applied);
        assert_eq!(ledger.claim(token), Claim::Rejected);

        // 2) 同文异消费:同一文字不同片段切片必须被页代拒绝。
        let whole = [part(31, 1, "你", 0), part(31, 2, "好", 1)];
        let split = [part(31, 3, "你", 0), part(31, 4, "好", 1)];
        let page_whole = reply("", &["你", "好"], 101);
        let mut page_split = reply("", &["你好"], 101);
        page_split.commit_parts = split.to_vec();
        assert_eq!(seal.observe(page(&page_whole, 2)), PageDecision::Accept);
        assert_eq!(seal.observe(page(&page_split, 2)), PageDecision::Reorder);
        let observed = ledger_observe(&mut ledger, 3, &whole, "你好");
        let token = observed.token.unwrap();
        record(
            ledger.complete(token, WriteExecution::Complete),
            &mut applied,
        );
        applied_batches += 1;
        let observed = ledger_observe(&mut ledger, 4, &split, "你好");
        let token = observed.token.unwrap();
        let ack = ledger.reject(token, WriteExecution::Stale);
        assert!(
            ack.unwrap()
                .outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Stale)
        );
        rejected_batches += 1;

        // 3) 翻回旧页:页代 Stale,同批新提交只回旧证明。
        let mut page_turn = reply("ni", &[], 102);
        page_turn.page = 1;
        assert_eq!(seal.observe(page(&page_turn, 3)), PageDecision::Accept);
        page_turn.page = 0;
        assert_eq!(seal.observe(page(&page_turn, 3)), PageDecision::Stale);
        let parts_old = [part(32, 1, "旧", 0)];
        let observed = ledger_observe(&mut ledger, 5, &parts_old, "旧");
        let token = observed.token.unwrap();
        let ack = ledger.reject(token, WriteExecution::Stale);
        assert!(
            ack.unwrap()
                .outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Stale)
        );
        rejected_batches += 1;

        // 4) 相同长度替换:另一个批次、另一段文字,必须照常写一次。
        let parts_a = [part(33, 1, "甲", 0)];
        let parts_b = [part(33, 2, "乙", 0)];
        let page_a = reply("", &["甲"], 103);
        let page_b = reply("", &["乙"], 104);
        assert_eq!(seal.observe(page(&page_a, 4)), PageDecision::Accept);
        assert_eq!(seal.observe(page(&page_b, 4)), PageDecision::Reorder);
        assert_eq!(seal.observe(page(&page_b, 5)), PageDecision::Accept);
        for (id, parts, text) in [(6u64, parts_a, "甲"), (7u64, parts_b, "乙")] {
            let observed = ledger_observe(&mut ledger, id, &parts, text);
            assert_eq!(observed.gate, BatchGate::New);
            let token = observed.token.unwrap();
            record(
                ledger.complete(token, WriteExecution::Complete),
                &mut applied,
            );
            applied_batches += 1;
        }

        // 5) 取消后晚成功:零写取消可同批重试,旧 token 迟到不能再写。
        let parts_cancel = [part(34, 1, "晚", 0)];
        let observed = ledger_observe(&mut ledger, 8, &parts_cancel, "晚");
        let old_token = observed.token.unwrap();
        assert!(
            ledger
                .complete(old_token, WriteExecution::Cancelled)
                .is_some()
        );
        assert_eq!(ledger.claim(old_token), Claim::Unknown);
        let retry = ledger_observe(&mut ledger, 8, &parts_cancel, "晚");
        assert_eq!(retry.gate, BatchGate::Retry);
        let new_token = retry.token.unwrap();
        assert_eq!(ledger.claim(new_token), Claim::Ready);
        assert!(ledger.claim(old_token) == Claim::Unknown);
        record(
            ledger.complete(new_token, WriteExecution::Complete),
            &mut applied,
        );
        assert!(
            ledger
                .complete(old_token, WriteExecution::Complete)
                .is_none()
        );
        applied_batches += 1;

        // 6) 编辑拒绝再试:失败(零写)可重试;部分/不明绝不整批重写。
        let parts_retry = [part(35, 1, "重", 0)];
        let observed = ledger_observe(&mut ledger, 9, &parts_retry, "重");
        let token = observed.token.unwrap();
        ledger.complete(token, WriteExecution::Failed);
        let retry = ledger_observe(&mut ledger, 9, &parts_retry, "重");
        assert_eq!(retry.gate, BatchGate::Retry);
        let token = retry.token.unwrap();
        record(
            ledger.complete(token, WriteExecution::Complete),
            &mut applied,
        );
        applied_batches += 1;
        let parts_half = [part(36, 1, "半", 0), part(36, 2, "截", 1)];
        let observed = ledger_observe(&mut ledger, 10, &parts_half, "半截");
        let token = observed.token.unwrap();
        ledger.complete(token, WriteExecution::AppliedPartial { exact: 1 });
        assert_eq!(
            ledger_observe(&mut ledger, 10, &parts_half, "半截").gate,
            BatchGate::AlreadyApplied
        );

        // 7) 错文档/旧实例:绝不写正文。
        let parts_wrong = [part(37, 1, "错", 0)];
        let mut foreign = batch_meta(11);
        foreign.session = 99;
        let observed = ledger
            .observe(Some(foreign), &parts_wrong, "错", 11, 0)
            .unwrap();
        assert_eq!(observed.gate, BatchGate::Rejected);
        assert!(!observed.text_safe);

        // 8) 异步失焦:捕获的旧文档仍按 allow_stale 写,新文档代次一变就拒。
        let parts_stale = [part(38, 1, "焦", 0)];
        let mut capture = capture();
        capture.parts = PartOrder::capture(&parts_stale);
        capture.commit_utf16 = 1;
        capture.preedit.clear();
        capture.composition = None;
        capture.composition_context = None;
        capture.allow_stale = true;
        let mut live = live();
        live.composition = None;
        live.composition_context = None;
        live.document_is_current = false;
        assert!(
            verify_edit(&capture, &live, &parts_stale, Some("焦")).write_commit,
            "失焦落定必须能写旧文档"
        );
        live.context_epoch = 4;
        assert!(
            verify_edit(&capture, &live, &parts_stale, Some("焦")).rejected(),
            "焦点代变了就不能再写旧文档"
        );

        // 9) 重入:同一页代并发的第二次应用只看到已写回,不重复提交。
        let parts_reentry = [part(39, 1, "入", 0)];
        let observed = ledger_observe(&mut ledger, 12, &parts_reentry, "入");
        let token = observed.token.unwrap();
        ledger.complete(token, WriteExecution::Complete);
        applied_batches += 1;
        assert_eq!(ledger.claim(token), Claim::AlreadyApplied);
        assert_eq!(
            ledger_observe(&mut ledger, 12, &parts_reentry, "入").gate,
            BatchGate::AlreadyApplied
        );

        // 不变量:每个可核实片段恰好 Applied 一次;没有错文档/未写先 ACK。
        for (id, count) in &applied {
            assert_eq!(*count, 1, "{id:?} 被 Applied 确认了 {count} 次");
        }
        assert_eq!(applied.len(), 8, "可核实批次丢写: {:?}", applied.len());
        assert_eq!(applied_batches, 7);
        assert!(rejected_batches >= 3);
        let (ledger_applied, ledger_rejected) = ledger.counters();
        assert_eq!(ledger_applied, 7);
        assert!(ledger_rejected >= 3);
    }
}
