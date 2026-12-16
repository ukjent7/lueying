//! 组句期间的停顿轮询:TSF 线程上挂一个 40ms 的 `WM_TIMER`,只在本线程组句时
//! 向 Server 拉一次当前内联文本。异步 25M 重排换了首选后,Server 不能直接写
//! 文档,由这里申请异步编辑会话把新首选写回;没有新按键也能保持一致。
//!
//! 定时器用线程定时器(`SetTimer(None, ...)`),回调仍在本 STA 消息泵上;
//! 宿主不泵消息时只是退回「下一键更新」,不会阻塞输入。
//!
//! 封口纪律:一旦某一版可见候选页经轮询写进 UI,同一输入代次内的后续轮询、
//! 迟到回复、同版本重复包与重连旧包都只能被拒。允许变化的只有写回上屏文本
//! (且同一提交批次只应用一次),候选顺序与内联文本绝不回写。日志只记匿名
//! 原因码、条数与微秒,不记任何候选/拼音正文。

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Instant;

use lueying_protocol::{CommitBatchMeta, Reply, Request};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use crate::client::Client;
use crate::edit;
use crate::log;
use crate::service::{Shared, SharedClient};

// 候选窗点选和 25M 停顿重排都靠这条轮询写回文档;40ms 内落地,
// 同时把「组句中每 40ms 一次管道往返」的代价控制在可忽略范围。
const INTERVAL_MS: u32 = 40;

/// 一页候选的稳定指纹;只装哈希与条数,不保留正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PageFingerprint {
    preedit_hash: u64,
    candidates_hash: u64,
    candidate_count: usize,
}

/// 轮询页的裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PageDecision {
    /// 首次见到这一页,允许封口。
    Accept,
    /// 同一页重复到达,不重绘。
    Duplicate,
    /// 旧版本/旧输入页,拒绝。
    Stale,
    /// 同一输入代次内的改序或覆盖,拒绝。
    Reorder,
}

impl PageDecision {
    fn applied(self) -> bool {
        matches!(self, Self::Accept)
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::Reorder => "reorder",
        }
    }
}

/// 提交批次身份;用于同版本重复回包的去重。
type CommitKey = (u64, u64, u64, u64);

const RECENT_BATCHES: usize = 4;

#[derive(Clone, Copy, Debug)]
struct BatchMemo {
    entries: [Option<CommitKey>; RECENT_BATCHES],
    next: usize,
}

impl Default for BatchMemo {
    fn default() -> Self {
        Self {
            entries: [None; RECENT_BATCHES],
            next: 0,
        }
    }
}

impl BatchMemo {
    fn seen(&self, key: CommitKey) -> bool {
        self.entries.iter().any(|entry| *entry == Some(key))
    }

    fn remember(&mut self, key: CommitKey) {
        self.entries[self.next] = Some(key);
        self.next = (self.next + 1) % RECENT_BATCHES;
    }
}

/// 已见候选页的封口状态。只在本 STA 线程读写。
#[derive(Clone, Debug, Default)]
struct PollSeal {
    session: u64,
    client_id: u32,
    input_revision: u64,
    publication_revision: u64,
    fingerprint: PageFingerprint,
    sealed: bool,
    batches: BatchMemo,
}

impl PollSeal {
    fn clear(&mut self) {
        *self = Self::default();
    }

    /// 组句已上屏:页可以重新封口,但最近的提交批次必须保留,
    /// 防止同一批重复回包再触发一次上屏。
    fn end_page(&mut self) {
        self.session = 0;
        self.client_id = 0;
        self.input_revision = 0;
        self.publication_revision = 0;
        self.fingerprint = PageFingerprint::default();
        self.sealed = false;
    }

    /// 观察一页应答。只有 `Accept` 允许改 UI;`Duplicate` 只更新发布版本。
    fn observe(
        &mut self,
        session: u64,
        client_id: u32,
        input_revision: u64,
        publication_revision: u64,
        fingerprint: PageFingerprint,
    ) -> PageDecision {
        if !self.sealed {
            self.seal(
                session,
                client_id,
                input_revision,
                publication_revision,
                fingerprint,
            );
            return PageDecision::Accept;
        }
        if self.session != session || self.client_id != client_id {
            // 重连/换线程:旧页作废,新页从零封口。
            self.seal(
                session,
                client_id,
                input_revision,
                publication_revision,
                fingerprint,
            );
            return PageDecision::Accept;
        }
        if self.input_revision != input_revision {
            // 输入真的变了(按键/编辑会话)才允许换页;旧版本仍不得倒写。
            if publication_revision < self.publication_revision {
                return PageDecision::Stale;
            }
            self.seal(
                session,
                client_id,
                input_revision,
                publication_revision,
                fingerprint,
            );
            return PageDecision::Accept;
        }
        if publication_revision < self.publication_revision {
            return PageDecision::Stale;
        }
        if fingerprint != self.fingerprint {
            // 同一输入代次内任何候选/内联文本变化都是改序或覆盖,一律拒绝。
            return PageDecision::Reorder;
        }
        if publication_revision > self.publication_revision {
            // 页内容完全相同,只推进版本,绝不重绘。
            self.publication_revision = publication_revision;
        }
        PageDecision::Duplicate
    }

    fn seal(
        &mut self,
        session: u64,
        client_id: u32,
        input_revision: u64,
        publication_revision: u64,
        fingerprint: PageFingerprint,
    ) {
        self.session = session;
        self.client_id = client_id;
        self.input_revision = input_revision;
        self.publication_revision = publication_revision;
        self.fingerprint = fingerprint;
        self.sealed = true;
    }
}

thread_local! {
    static SEAL: RefCell<PollSeal> = const { RefCell::new(PollSeal {
        session: 0,
        client_id: 0,
        input_revision: 0,
        publication_revision: 0,
        fingerprint: PageFingerprint {
            preedit_hash: 0,
            candidates_hash: 0,
            candidate_count: 0,
        },
        sealed: false,
        batches: BatchMemo {
            entries: [None; RECENT_BATCHES],
            next: 0,
        },
    }) };
}

fn clear_seal() {
    SEAL.with(|seal| seal.borrow_mut().clear());
}

fn stable_hash(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn page_fingerprint(reply: &Reply) -> PageFingerprint {
    let preedit_hash = stable_hash(0xCBF2_9CE4_8422_2325, reply.preedit.as_bytes());
    let mut candidates_hash = 0xCBF2_9CE4_8422_2325;
    for candidate in &reply.candidates {
        candidates_hash = stable_hash(candidates_hash, candidate.as_bytes());
        // 分隔符避免 ["ab","c"] 与 ["a","bc"] 同哈希。
        candidates_hash = stable_hash(candidates_hash, &[0xFF]);
    }
    PageFingerprint {
        preedit_hash,
        candidates_hash,
        candidate_count: reply.candidates.len(),
    }
}

fn commit_key(batch: CommitBatchMeta) -> CommitKey {
    (
        batch.session,
        batch.incarnation,
        batch.focus_epoch,
        batch.batch_id,
    )
}

struct PollContext {
    client: SharedClient,
    shared: Rc<Shared>,
    client_id: u32,
    session: u64,
}

thread_local! {
    static ACTIVE: RefCell<Option<Rc<PollContext>>> = const { RefCell::new(None) };
}

pub(crate) struct PollTimer {
    id: usize,
}

impl PollTimer {
    pub(crate) fn new(
        client: SharedClient,
        shared: Rc<Shared>,
        client_id: u32,
        session: u64,
    ) -> Option<Self> {
        let id = unsafe { SetTimer(None, 0, INTERVAL_MS, Some(timer_proc)) };
        if id == 0 {
            log("停顿轮询定时器创建失败,退回按键时更新");
            return None;
        }
        // 新定时器属于新的组合/线程:旧封口页一律作废。
        clear_seal();
        ACTIVE.with(|active| {
            *active.borrow_mut() = Some(Rc::new(PollContext {
                client,
                shared,
                client_id,
                session,
            }));
        });
        Some(Self { id })
    }
}

impl Drop for PollTimer {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.borrow_mut().take());
        clear_seal();
        unsafe {
            let _ = KillTimer(None, self.id);
        }
    }
}

unsafe extern "system" fn timer_proc(_hwnd: HWND, _msg: u32, _id: usize, _time: u32) {
    let context = ACTIVE.with(|active| active.borrow().clone());
    if let Some(context) = context {
        let _ = catch_unwind(AssertUnwindSafe(|| poll_once(&context)));
    }
}

fn poll_once(context: &PollContext) {
    // 编辑会话只把结果留在内存;定时器是离开编辑锁后的固定发送点。
    crate::client::flush_commit_acks(&context.shared, &context.client);
    if !context.shared.composing() {
        clear_seal();
        return;
    }
    let Ok(mut guard) = context.client.try_borrow_mut() else {
        return;
    };
    let Some(client) = guard.as_mut() else {
        return;
    };
    let started = Instant::now();
    let reply = match client.round_trip(&Request::Sync {
        session: context.session,
    }) {
        Some(reply) => reply,
        None => {
            *guard = None;
            crate::client::note_disconnect();
            clear_seal();
            return;
        }
    };
    drop(guard);
    // 模式位是全局事实,旧页也可以安全同步;候选与内联文本不能。
    context.shared.set_chinese(reply.chinese);
    context.shared.set_fullwidth(reply.fullwidth);
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let input_revision = context.shared.revision.get();
    let fingerprint = page_fingerprint(&reply);
    let (decision, duplicate_commit) = SEAL.with(|seal| {
        let mut seal = seal.borrow_mut();
        let decision = seal.observe(
            context.session,
            context.client_id,
            input_revision,
            reply.publication_revision,
            fingerprint,
        );
        let mut duplicate_commit = false;
        if let Some(batch) = reply.commit_batch {
            let key = commit_key(batch);
            duplicate_commit = seal.batches.seen(key);
            if !duplicate_commit {
                seal.batches.remember(key);
            }
        }
        (decision, duplicate_commit)
    });
    let has_commits = !reply.commits.is_empty() && !duplicate_commit;
    if !decision.applied() && !has_commits {
        // 迟到/重复/改序的页整页丢弃,不碰候选 UI、不碰文档。
        if decision != PageDecision::Duplicate {
            log(&format!(
                "轮询封页拒收 code={} us={} 候选={} 重复提交={}",
                decision.reason(),
                elapsed_us,
                fingerprint.candidate_count,
                u8::from(duplicate_commit)
            ));
        }
        return;
    }
    if decision.applied() {
        crate::ui_element::sync(&context.shared, &context.client, &reply);
    } else {
        // 提交文本仍然有效,但候选页是旧的:只收掉候选元素,绝不重绘旧名单。
        crate::ui_element::end(&context.shared, &context.client);
    }
    if decision == PageDecision::Duplicate && !has_commits {
        return;
    }
    if !has_commits && reply.preedit == context.shared.preedit.borrow().as_str() {
        return;
    }
    let revision = context.shared.revision.get();
    let base = context.shared.preedit.borrow().clone();
    let Some(document) = context.shared.last_context.borrow().clone() else {
        return;
    };
    let commits = if has_commits {
        reply.commits.concat()
    } else {
        String::new()
    };
    // 旧页只允许带上屏文本;preedit 用空串收组句,不能把旧拼音写回当前文档。
    let preedit = if decision.applied() {
        reply.preedit.clone()
    } else {
        String::new()
    };
    let client: Rc<RefCell<Option<Client>>> = Rc::clone(&context.client);
    if let Err(error) = edit::request_update(
        &document,
        context.client_id,
        context.session,
        Rc::clone(&context.shared),
        client,
        edit::Write {
            commit: (!commits.is_empty()).then_some(commits),
            parts: reply.commit_parts,
            batch: reply.commit_batch,
            preedit,
            key: None,
            guard: Some(edit::Guard {
                revision,
                base_preedit: base,
            }),
            allow_stale: false,
        },
    ) {
        log(&format!("轮询写回文档失败: {error}"));
    }
    if has_commits {
        // 上屏会结束组句;下一轮必须重新开始封口,但保留批次去重环。
        SEAL.with(|seal| seal.borrow_mut().end_page());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint(preedit: u64, candidates: u64, count: usize) -> PageFingerprint {
        PageFingerprint {
            preedit_hash: preedit,
            candidates_hash: candidates,
            candidate_count: count,
        }
    }

    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[test]
    fn sealed_page_rejects_stale_duplicate_and_reordered_replies() {
        let mut seal = PollSeal::default();
        let page = fingerprint(10, 20, 4);
        assert_eq!(seal.observe(1, 2, 100, 7, page), PageDecision::Accept);
        assert_eq!(seal.observe(1, 2, 100, 7, page), PageDecision::Duplicate);
        assert_eq!(
            seal.observe(1, 2, 100, 8, fingerprint(10, 21, 4)),
            PageDecision::Reorder
        );
        assert_eq!(seal.observe(1, 2, 100, 6, page), PageDecision::Stale);
        // 同一输入代次但内联文本变了(迟到旧拼音):也按改序拒绝。
        assert_eq!(
            seal.observe(1, 2, 100, 7, fingerprint(11, 20, 4)),
            PageDecision::Reorder
        );
        // 只有新输入代次允许重新封口。
        assert_eq!(
            seal.observe(1, 2, 101, 8, fingerprint(11, 20, 4)),
            PageDecision::Accept
        );
        // 重连换客户端同样重新封口。
        assert_eq!(
            seal.observe(1, 3, 101, 8, fingerprint(11, 20, 4)),
            PageDecision::Accept
        );
    }

    #[test]
    fn commit_batches_are_deduplicated_in_a_small_ring() {
        let mut memo = BatchMemo::default();
        let key = (1, 2, 3, 4);
        assert!(!memo.seen(key));
        memo.remember(key);
        assert!(memo.seen(key));
        for index in 0..RECENT_BATCHES {
            memo.remember((1, 2, 3, index as u64));
        }
        assert!(!memo.seen(key), "超出环的旧批次可以重新记录");
        assert!(memo.seen((1, 2, 3, 0)));
    }

    /// 10,000 轮随机乱序:同一输入代次内绝不接受改序;重复包不重绘;
    /// 新输入代次与重连仍可正常封口。
    #[test]
    fn random_poll_interleavings_never_accept_a_reorder() {
        let mut seal = PollSeal::default();
        let mut rng = 0x5EED_1234_ABCD_9876u64;
        let mut applied = 0u64;
        let mut rejected = 0u64;
        let mut duplicate = 0u64;
        let mut sealed_fingerprint: Option<(u64, u32, u64, PageFingerprint)> = None;
        for round in 0..10_000u64 {
            let session = 1u64;
            let client = if splitmix64(&mut rng) % 23 == 0 { 9 } else { 2 };
            let input_revision = round / 13;
            let publication = splitmix64(&mut rng) % 11;
            let page = fingerprint(
                splitmix64(&mut rng) % 3,
                splitmix64(&mut rng) % 5,
                (splitmix64(&mut rng) % 6) as usize,
            );
            let decision = seal.observe(session, client, input_revision, publication, page);
            match decision {
                PageDecision::Accept => {
                    applied += 1;
                    if let Some((last_session, last_client, last_input, last_page)) =
                        sealed_fingerprint
                        && last_session == session
                        && last_client == client
                        && last_input == input_revision
                    {
                        assert_eq!(last_page, page, "同一输入代次不得接受改序");
                    }
                    sealed_fingerprint = Some((session, client, input_revision, page));
                }
                PageDecision::Duplicate => duplicate += 1,
                PageDecision::Stale | PageDecision::Reorder => rejected += 1,
            }
        }
        assert!(applied > 0 && rejected > 0 && duplicate > 0);
    }
}
