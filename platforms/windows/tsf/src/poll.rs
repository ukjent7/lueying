//! 组句期间的停顿轮询:TSF 线程上挂一个 40ms 的 `WM_TIMER`,只在本线程组句时
//! 向 Server 拉一次当前内联文本。异步 25M 重排换了首选后,Server 不能直接写
//! 文档,由这里申请异步编辑会话把新首选写回;没有新按键也能保持一致。
//!
//! 定时器用线程定时器(`SetTimer(None, ...)`),回调仍在本 STA 消息泵上;
//! 宿主不泵消息时只是退回「下一键更新」,不会阻塞输入。
//!
//! 封口纪律:首个键回包与轮询 `Sync` 共用 [`crate::writeback::PageSeal`]。
//! 一旦某一版可见页被封口,同一输入代次内的后续轮询、迟到回复、同版本重复包
//! 与重连旧包都只能被拒;用户翻页(页号/页宽变化且发布版本前进)是新意图。
//! 拒页时同批次的未见提交一律不写文档,并由提交账本回 `Stale` 证明,避免旧文档
//! 或失焦后意外写入。候选顺序与内联文本绝不回写。日志只记匿名原因码、条数与
//! 微秒,不记任何候选/拼音正文。

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Instant;

use lueying_protocol::{Reply, Request};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use crate::edit;
use crate::log;
use crate::service::{Shared, SharedClient};
use crate::writeback::{BatchGate, CallbackKind, PageDecision, PageIdentity, WriteExecution};

// 候选窗点选和 25M 停顿重排都靠这条轮询写回文档;40ms 内落地,
// 同时把「组句中每 40ms 一次管道往返」的代价控制在可忽略范围。
const INTERVAL_MS: u32 = 40;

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
        shared.seal.borrow_mut().clear();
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
        ACTIVE.with(|active| {
            if let Some(context) = active.borrow_mut().take() {
                context.shared.seal.borrow_mut().clear();
            }
        });
        unsafe {
            let _ = KillTimer(None, self.id);
        }
    }
}

unsafe extern "system" fn timer_proc(_hwnd: HWND, _msg: u32, _id: usize, _time: u32) {
    let context = ACTIVE.with(|active| active.borrow().clone());
    if let Some(context) = context {
        let _ = catch_unwind(AssertUnwindSafe(|| poll_once(&context, None)));
    }
}

/// 拒页:同一批次的未见提交绝不写文档,由账本回旧证明。
/// 返回随附给 Server 的证明(可能为空,例如同批次已在途/已写过)。
fn reject_page_commits(
    context: &PollContext,
    reply: &Reply,
) -> Option<lueying_protocol::CommitAckBatch> {
    let meta = reply.commit_batch?;
    let commit = reply.commits.concat();
    let mut ledger = context.shared.ledger.borrow_mut();
    let observed = ledger.observe(
        Some(meta),
        &reply.commit_parts,
        &commit,
        context.session,
        crate::client::now_ms(),
    )?;
    match observed.gate {
        // 这一页是首次见到的批次,但页本身已被封页代拒绝:整批判旧。
        BatchGate::New | BatchGate::Retry => observed
            .token
            .and_then(|token| ledger.reject(token, WriteExecution::Stale)),
        // 范围/实例/焦点校验已经判旧,证明原样带回。
        BatchGate::Rejected => observed.ack,
        // 已写过或在途:不能改判,也不能重复确认。
        BatchGate::AlreadyApplied | BatchGate::InFlight => None,
    }
}

/// 首键恰好早于 40ms 定时器时，先按原顺序处理已完成的上屏和撤销。
/// 复用轮询的验票、延迟键和写回逻辑，不丢弃 Applied 可能带回的提交。
pub(crate) fn flush_receipts(shared: &Rc<Shared>, client: &SharedClient, deadline: Instant) {
    let context = PollContext {
        shared: shared.clone(),
        client: client.clone(),
        client_id: shared.tid.get(),
        session: shared.session,
    };
    let count = shared.receipts.borrow().len();
    for _ in 0..count {
        let before = shared.receipts.borrow().len();
        if before == 0 || Instant::now() >= deadline {
            break;
        }
        poll_once(&context, Some(deadline));
        if shared.receipts.borrow().len() >= before {
            break;
        }
    }
}

fn poll_once(context: &PollContext, key_deadline: Option<Instant>) {
    // 编辑会话只把结果留在内存;定时器是离开编辑锁后的固定入队点。
    // 入队是纯内存移动,不写管道、不等应答。
    crate::client::flush_commit_acks(&context.shared, &context.client);
    if !context.shared.composing() && context.shared.receipts.borrow().is_empty() {
        context.shared.seal.borrow_mut().clear();
        return;
    }
    // 即使宿主漏发失焦事件，旧文档的 Applied 也不能越过窗口边界。
    let epoch = context.shared.context_epoch.get();
    let document = context.shared.last_context.borrow().clone();
    let current = document.is_some_and(|doc| {
        !crate::context::keyboard_disabled(&doc)
            && context.shared.input_focus.get().is_some_and(|focus| {
                crate::context_probe::focused(&doc, &context.shared) == Some(focus)
            })
    });
    if epoch != context.shared.context_epoch.get() {
        return;
    }
    if !current {
        crate::service::invalidate_input(
            &context.shared,
            &context.client,
            crate::privacy::ProbePrivacy::Unknown,
        );
        return;
    }
    let ticket = if key_deadline.is_some() {
        context
            .shared
            .begin_callback(CallbackKind::Key, crate::writeback::KEY_CALLBACK_BUDGET_MS)
    } else {
        context.shared.begin_callback(
            CallbackKind::Sync,
            crate::writeback::SYNC_CALLBACK_BUDGET_MS,
        )
    };
    let remaining = ticket.remaining_ms(crate::client::now_ms()).max(1);
    let deadline = key_deadline
        .unwrap_or_else(|| Instant::now() + std::time::Duration::from_millis(remaining));
    let Ok(mut guard) = context.client.try_borrow_mut() else {
        return;
    };
    let Some(client) = guard.as_mut() else {
        return;
    };
    let started = Instant::now();
    let receipt = context.shared.receipts.borrow_mut().pop_front();
    let request = match receipt {
        Some(op) => Request::V1 {
            session: context.session,
            op,
        },
        None => Request::Sync {
            session: context.session,
        },
    };
    let (seq, reply) = match client.request_until(&request, deadline) {
        crate::client::Outcome::Reply { seq, reply } => (seq, reply),
        crate::client::Outcome::NotSubmitted => {
            if let Request::V1 { op, .. } = request {
                context.shared.receipts.borrow_mut().push_front(op);
            }
            // 明确未提交:不阻断后续按键,也不改封页。
            return;
        }
        crate::client::Outcome::Uncertain { seq } => {
            *guard = None;
            drop(guard);
            crate::client::note_disconnect();
            context.shared.note_uncertain(seq, CallbackKind::Sync);
            context.shared.seal.borrow_mut().clear();
            return;
        }
    };
    context.shared.note_ticket(ticket, seq);
    // 已核实回包后,先按原 seq 查上一轮 Uncertain 的内存回执。
    let resubmit = context.shared.resolve_uncertain(client);
    let mut resubmit_result = Vec::new();
    for original in resubmit {
        // 补交必须复用同一张票的剩余绝对截止,不能重新开一段预算。
        let again = client.request_until(
            &Request::Sync {
                session: context.session,
            },
            deadline,
        );
        resubmit_result.push((
            original,
            matches!(again, crate::client::Outcome::Reply { .. }),
        ));
    }
    let authorized = client.authorization().permits_outbound();
    drop(guard);
    if matches!(
        request,
        Request::V1 {
            op: lueying_protocol::v1::Operation::CancelWrite
                | lueying_protocol::v1::Operation::Undo(_),
            ..
        }
    ) {
        context.shared.seal.borrow_mut().clear();
        context.shared.input_active.set(false);
        return;
    }
    for (original, ok) in resubmit_result {
        if ok {
            context.shared.uncertain.borrow_mut().confirm(original);
        } else {
            context.shared.uncertain.borrow_mut().fail(original);
            log(&format!("待核 seq={original} 补交失败:计失败"));
        }
    }
    // 统一验票:连接/实例/序号/意图/页代/动作全表/隐私/焦点代。
    let action = crate::writeback::validate_action_table(&reply);
    let verdict = context
        .shared
        .verify_reply_authorized(&ticket, seq, authorized, &reply, action);
    if matches!(verdict, crate::writeback::ReplyVerdict::Reject(_)) {
        log(&format!(
            "轮询回包未通过验票 reason={} 提交段={}",
            verdict.reason(),
            crate::logfmt::commit_count(&reply.commits)
        ));
        let reject_ack = reject_page_commits(context, &reply);
        let _ = context.shared.queue_ack(reject_ack);
        return;
    }
    // 实例代/焦点代与模式位是全局事实,验票通过后才同步。
    let incarnation = context.shared.note_instance(&reply);
    if verdict.allows_global() {
        context.shared.set_chinese(reply.chinese);
        context.shared.set_fullwidth(reply.fullwidth);
    }
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let input_revision = context.shared.revision.get();
    let identity = PageIdentity::from_reply(
        &reply,
        context.session,
        incarnation,
        context.client_id,
        input_revision,
    );
    let candidate_count = reply.candidates.len();
    let decision = context.shared.seal.borrow_mut().observe(identity);
    let verdict = verdict.with_page(decision, context.shared.seal.borrow().sealed_batch());
    if matches!(decision, PageDecision::Stale | PageDecision::Reorder) {
        // 迟到/改序的页整页丢弃:不碰候选 UI,不把未见提交写进文档。
        // 同批次的未见提交由账本同步判旧,Server 收到 Stale 后不会学习。
        let reject_ack = reject_page_commits(context, &reply);
        let _ = context.shared.queue_ack(reject_ack);
        log(&format!(
            "轮询封页拒收 code={} us={} 候选={} 提交段={}",
            decision.reason(),
            elapsed_us,
            candidate_count,
            crate::logfmt::commit_count(&reply.commits)
        ));
        return;
    }
    if decision.applied() && verdict.commits_allowed() {
        context.shared.input_active.set(!reply.preedit.is_empty());
        // 新页:同步候选 UI。重复页绝不重绘。
        crate::ui_element::sync(&context.shared, &context.client, &reply);
    }
    let revision = context.shared.revision.get();
    let base = context.shared.preedit.borrow().clone();
    let Some(document) = context.shared.last_context.borrow().clone() else {
        return;
    };
    let commits = reply.commits.concat();
    let plan = context
        .shared
        .plan_commit(&reply, &commits, &document, false, decision);
    let _ = context.shared.queue_ack(plan.reject_ack);
    let has_commits = plan.write_commit && !commits.is_empty();
    if !has_commits {
        // 重复页没有新提交:不改内联文本,也不重排候选。
        if !decision.applied() || reply.preedit == context.shared.preedit.borrow().as_str() {
            return;
        }
    }
    // 重复页只允许补上已登记原批的未见提交;内联文本仍以已封页为准。
    let preedit = if decision.applied() && verdict.preedit_allowed() {
        reply.preedit.clone()
    } else {
        String::new()
    };
    if !has_commits
        && preedit.is_empty()
        && !(commits.is_empty() && decision.applied() && verdict.preedit_allowed())
    {
        return;
    }
    if let Err(error) = edit::request_update(
        &document,
        context.client_id,
        context.session,
        Rc::clone(&context.shared),
        context.client.clone(),
        edit::Write {
            commit: has_commits.then_some(commits),
            parts: reply.commit_parts.clone(),
            batch: reply.commit_batch,
            preedit,
            key: None,
            guard: Some(edit::Guard {
                revision,
                base_preedit: base,
            }),
            allow_stale: false,
            token: plan.token,
            ack_settled: plan.settled,
        },
    ) {
        log(&format!("轮询写回文档失败: {error}"));
    }
    if has_commits {
        // 上屏会结束组句;下一轮必须重新开始封口。
        context.shared.seal.borrow_mut().end_page();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(preedit: &str, commits: &[&str], publication: u64) -> Reply {
        let mut reply = Reply {
            commits: commits.iter().map(|text| (*text).to_string()).collect(),
            preedit: preedit.to_string(),
            publication_revision: publication,
            candidates: vec!["甲".to_string()],
            page_size: 5,
            ..Reply::default()
        };
        reply.commit_parts = commits
            .iter()
            .enumerate()
            .map(|(index, text)| {
                lueying_protocol::CommitPart::new(
                    lueying_protocol::WireCommitId {
                        instance: 1,
                        counter: index as u64 + 1,
                    },
                    *text,
                    index as u32,
                )
            })
            .collect();
        reply
    }

    fn page(reply: &Reply, revision: u64) -> PageIdentity {
        PageIdentity::from_reply(reply, 1, 2, 9, revision)
    }

    #[test]
    fn poll_page_uses_the_same_seal_as_the_first_key_reply() {
        let mut seal = crate::writeback::PageSeal::default();
        let first = reply("ni", &[], 10);
        // 首个键回包先封页。
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Accept);
        // 轮询看到同一页:重复,不重绘。
        assert_eq!(seal.observe(page(&first, 100)), PageDecision::Duplicate);
        // 同一输入代次内改序:拒绝。
        let reordered = reply("ni", &[], 11);
        let mut reordered = reordered;
        reordered.highlight = 1;
        assert_eq!(seal.observe(page(&reordered, 100)), PageDecision::Reorder);
        // 新按键代次:重新封口。
        assert_eq!(seal.observe(page(&first, 101)), PageDecision::Accept);
    }
}
