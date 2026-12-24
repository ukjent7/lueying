//! 文本服务主体:激活/停用、按键接收、焦点通知、显示属性提供。
//! 键在 TestKeyDown 阶段经管道送 Server 预演并缓存应答,OnKeyDown 只应用文档更新;
//! Server 不在时全部放行(字母直通,防死键盘)。

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::{Duration, Instant};

use lueying_protocol::{Reply, Request};
use windows::Win32::Foundation::FALSE;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::TextServices::{
    ITfComposition, ITfContext, ITfDisplayAttributeProvider, ITfEditRecord, ITfFunctionProvider,
    ITfKeyEventSink, ITfKeystrokeMgr, ITfLangBarItemButton, ITfLangBarItemSink, ITfSource,
    ITfSourceSingle, ITfTextEditSink, ITfTextEditSink_Impl, ITfTextInputProcessor,
    ITfTextInputProcessor_Impl, ITfTextInputProcessorEx, ITfTextInputProcessorEx_Impl,
    ITfTextLayoutSink, ITfThreadFocusSink, ITfThreadFocusSink_Impl, ITfThreadMgr, ITfUIElementMgr,
    TF_LBI_ICON, TF_LBI_TEXT, TF_LBI_TOOLTIP, TF_MOD_CONTROL, TF_PRESERVEDKEY, TF_TMAE_SECUREMODE,
};
use windows::core::{BOOL, GUID, IUnknown, IUnknownImpl, Interface, Ref, Result, implement};

use crate::apartment::ApartmentState;
use crate::attr;
use crate::client::Client;
use crate::edit;
use crate::log;
use crate::privacy::ProbePrivacy;
use crate::writeback::{
    AckQueue, ActionTableVerdict, AnchorVerdict, BatchGate, CallbackClock, CallbackKind,
    CallbackTicket, CommitLedger, LocalView, PageDecision, PageIdentity, PageSeal, Receipt,
    ReplyVerdict, ReplyView, Resolution, UncertainBook, WriteAnchor, validate_action_table,
    validate_anchor, verify_reply,
};
use lueying_win_keys::{self as keys, KeyTap};

/// 保留键 Ctrl+.：切换中文标点。GUID 只在本 DLL 内解释,取值稳定即可。
const GUID_PRESERVED_PUNCT: GUID = GUID::from_u128(0x5c7a4b0e_2f61_4a6b_9c1d_7e8f0a1b2c3d);
/// VK_OEM_PERIOD。
const VK_OEM_PERIOD: u32 = 0xBE;

/// 跨按键存活的组句状态(STA 单线程,Rc 传递)。
pub(crate) struct Shared {
    pub composition: RefCell<Option<ITfComposition>>,
    /// 组句所属的上下文;异步编辑会话跨输入框执行时不能复用旧上下文的组句。
    pub composition_context: RefCell<Option<ITfContext>>,
    /// 文档里当前的内联文本,轮询时用来判断异步结果是否已经写过。
    pub preedit: RefCell<String>,
    /// 最近一次按键的上下文,停顿重排写回文档时申请编辑会话用。
    pub last_context: RefCell<Option<ITfContext>>,
    /// 按键/焦点/组句变化计数;轮询结果必须带着发出时的计数才能落地。
    pub revision: Cell<u64>,
    /// Server 已接受输入，异步写回可能尚未建立 ITfComposition。
    pub input_active: Cell<bool>,
    pub pending_writes: Cell<usize>,
    pub input_focus: Cell<Option<crate::privacy::Focus>>,
    /// 焦点代次;异步读到的旧窗口文本不能覆盖新窗口的上下文。
    pub context_epoch: Cell<u64>,
    /// 同一焦点代次内的采集序号;晚到的旧查询据此丢弃。
    pub context_sequence: Cell<u64>,
    /// 会话号:宿主线程 id。
    pub session: u64,
    /// 当前 TSF client id(编辑会话要用)。
    pub tid: Cell<u32>,
    /// 中文模式;语言栏指示器与 Caps 恢复用它。
    pub chinese: Cell<bool>,
    /// 全角模式;与系统「转换模式」compartment 的 FULLSHAPE 位同步。
    pub fullwidth: Cell<bool>,
    /// 线程管理器:写系统「转换模式」「输入法开/关」compartment 用。
    pub thread_mgr: RefCell<Option<ITfThreadMgr>>,
    /// 正在写 compartment;期间收到的 OnChange 是这次写入的回声,不再上报。
    pub mode_writing: Cell<bool>,
    /// 语言栏更新回调,由按钮在 AddItem 后登记。
    pub langbar_sink: RefCell<Option<ITfLangBarItemSink>>,
    /// TSF 候选 UI 元素管理器;激活时缓存,停用时清空。
    pub ui_mgr: RefCell<Option<ITfUIElementMgr>>,
    /// 布局变化触发的光标重报已排队;值是排队时的组合/焦点代次。
    pub caret_pending: Cell<Option<u64>>,
    /// 组合/焦点代次;异步只读回调不得清或报告更新后的状态。
    pub caret_generation: Cell<u64>,
    /// 组合开始时的 context 静态 transitory 标志;只作同格证据之一。
    pub context_transitory: Cell<bool>,
    /// 当前组合/焦点作用域内的候选锚点策略。
    pub caret_anchor: RefCell<crate::edit::caret::anchor::Anchor>,
    /// 最近一次成功送达 Server 的 accepted 坐标;失败留待下次真实测量重试。
    pub caret_delivered: Cell<Option<(i32, i32, i32, i32)>>,
    /// 当前候选 UI 元素 ID;`UI_ID_NONE` 表示没有登记。
    pub ui_id: Cell<u32>,
    /// 宿主是否接管候选绘制;Server 据此收起自己的候选窗。
    pub ui_host_draws: Cell<bool>,
    /// 候选 UI 元素的快照,与 Server 应答同步。
    pub ui_snapshot: RefCell<crate::ui_element::Snapshot>,
    /// 编辑会话结束后待发送的写回证明。只在离开编辑锁后入有界异步队列,
    /// 绝不在 `DoEditSession` 内同步往返 Server。
    pub pending_acks: RefCell<AckQueue>,
    /// 统一封页代:首个键回包与轮询 `Sync` 共用同一份身份与代次。
    pub seal: RefCell<PageSeal>,
    /// 提交三态账本:写回前只登记 `Pending`,编辑会话真正完成才晋升。
    pub ledger: RefCell<CommitLedger>,
    /// 最近一次按键请求已完整写出但没有拿到应答:已消费待核实,
    /// 禁止本地透传同一键(防重复输入),用下一轮 `Sync` 对齐文档。
    pub consumed_unverified: std::cell::Cell<bool>,
    pub paired_keys: Cell<bool>,
    pub anchor: Cell<Option<crate::ranges::Anchor>>,
    pub receipts: RefCell<std::collections::VecDeque<lueying_protocol::v1::Operation>>,
    pub tracked: RefCell<
        Option<(
            windows::Win32::UI::TextServices::ITfRange,
            lueying_protocol::v1::RangePart,
            u32,
        )>,
    >,
    key_sequence: Cell<u64>,
    /// 最近一次已知的 Server 会话实例代 / 焦点代(0 = 未知)。
    pub wire_incarnation: std::cell::Cell<u64>,
    pub wire_focus_epoch: std::cell::Cell<u64>,
    /// 本地连接代:每建一条新连接递增。旧连接的回包不得落地。
    pub connection_epoch: Cell<u64>,
    /// 当前回调链的绝对截止(首个相关回调建立)。
    pub clock: RefCell<Option<CallbackClock>>,
    /// 最近一次出站票与序号;应用阶段据此验票。
    pub last_ticket: RefCell<Option<(CallbackTicket, u64)>>,
    /// 已核实过的最大请求序号;迟到的旧序号一律拒绝。
    pub last_seq: Cell<u64>,
    /// 当前范围的隐私策略，焦点或连接变化后必须重新核验。
    pub privacy: Cell<ProbePrivacy>,
    /// Uncertain 待核本:按原 seq 查回执,无证据计失败。
    pub uncertain: RefCell<UncertainBook>,
    /// 按键回调重入闸;只在同一 STA 线程读写。
    pub reentry: RefCell<crate::writeback::ReentryGate>,
}

/// 一批提交的写前计划。`token` 只有真正可以写时才给;
/// `reject_ack` 是必须同步回给 Server 的旧证明。
#[derive(Default)]
pub(crate) struct CommitPlan {
    pub(crate) token: Option<u64>,
    pub(crate) write_commit: bool,
    pub(crate) reject_ack: Option<lueying_protocol::CommitAckBatch>,
    pub(crate) reason: &'static str,
    pub(crate) learning_blocked: bool,
    /// 这批提交是否已由账本/拒页处理完毕,编辑会话不得再补一条证明。
    pub(crate) settled: bool,
}

mod keysink;
mod providers;

impl Shared {
    pub(crate) fn composing(&self) -> bool {
        self.composition.borrow().is_some()
    }

    pub(crate) fn input_in_progress(&self) -> bool {
        self.input_active.get()
            || self.composing()
            || self.pending_writes.get() > 0
            || !self.receipts.borrow().is_empty()
    }

    pub(crate) fn touch(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
    }

    pub fn clear_ranges(&self) {
        self.anchor.set(None);
        self.tracked.borrow_mut().take();
        self.receipts.borrow_mut().clear();
    }
    pub fn cancel_range(&self) {
        self.clear_ranges();
        self.receipts
            .borrow_mut()
            .push_back(lueying_protocol::v1::Operation::CancelWrite);
    }
    pub(crate) fn bump_context_epoch(&self) {
        self.clear_ranges();
        self.context_epoch
            .set(self.context_epoch.get().wrapping_add(1));
        self.context_sequence.set(0);
        self.caret_generation
            .set(self.caret_generation.get().wrapping_add(1));
        self.caret_pending.set(None);
        self.caret_anchor.borrow_mut().reset();
        self.caret_delivered.set(None);
        self.context_transitory.set(false);
        self.input_active.set(false);
        self.pending_writes.set(0);
        self.input_focus.set(None);
        self.privacy.set(ProbePrivacy::Unknown);
        self.wire_focus_epoch.set(0);
        self.seal.borrow_mut().clear();
        self.last_ticket.borrow_mut().take();
    }

    /// 记下应答里的会话实例代/焦点代,返回当前实例代。
    /// 实例代只增不减;同一实例内焦点代只增不减。旧代应答由此可判。
    pub(crate) fn note_instance(&self, reply: &Reply) -> u64 {
        if let Some(batch) = reply.commit_batch {
            if batch.incarnation > self.wire_incarnation.get() {
                self.wire_incarnation.set(batch.incarnation);
                self.wire_focus_epoch.set(batch.focus_epoch);
            } else if batch.incarnation == self.wire_incarnation.get() {
                self.wire_focus_epoch
                    .set(self.wire_focus_epoch.get().max(batch.focus_epoch));
            }
        }
        self.wire_incarnation.get()
    }

    /// 首个相关回调建立绝对截止;同一输入代次内的 Key→Settle 复用一张票。
    pub(crate) fn begin_callback(&self, kind: CallbackKind, budget_ms: u64) -> CallbackTicket {
        let now = crate::client::now_ms();
        let epoch = self.context_epoch.get();
        let revision = self.revision.get();
        let mut clock = self.clock.borrow_mut();
        // 只有按键链路(Key→Settle)复用;轮询/模式/焦点每次回调都是新链,
        // 否则 300ms 后所有轮询都会撞上已过期的旧截止。
        let reusable = matches!(kind, CallbackKind::Key | CallbackKind::Settle)
            && clock
                .as_ref()
                .is_some_and(|current| current.reusable(kind, now, epoch, revision));
        if !reusable {
            *clock = Some(CallbackClock::begin(kind, now, epoch, revision, budget_ms));
        }
        let mut ticket = clock.as_mut().expect("截止刚建立").ticket(now, budget_ms);
        ticket.connection = self.connection_epoch.get();
        ticket
    }

    /// 重连:连接代递增,旧连接的所有封页/回包作废。
    pub(crate) fn note_new_connection(&self) {
        self.bump_context_epoch();
        self.last_context.borrow_mut().take();
        edit::clear_composition(self);
        self.wire_incarnation.set(0);
        self.connection_epoch
            .set(self.connection_epoch.get().wrapping_add(1));
        self.last_seq.set(0);
    }

    /// 当前连接是否已通过 v6/对端身份授权。
    pub(crate) fn authorized(&self, client: &SharedClient) -> bool {
        client
            .try_borrow()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .map(|connection| connection.authorization().permits_outbound())
            })
            .unwrap_or(false)
    }

    /// 本地视角:连接/实例/焦点/文档/隐私。
    pub(crate) fn local_view(&self, authorized: bool) -> LocalView {
        let document = self
            .last_context
            .borrow()
            .as_ref()
            .map(|context| context.as_raw() as usize);
        LocalView {
            connection: self.connection_epoch.get(),
            instance: self.wire_incarnation.get(),
            focus_epoch: self.wire_focus_epoch.get(),
            input_epoch: self.context_epoch.get(),
            document,
            document_alive: document.is_some(),
            authorized,
            privacy: self.privacy.get(),
        }
    }

    /// 统一验票。任何 `Shared` 变更之前必须先过这里。
    pub(crate) fn verify_reply(
        &self,
        ticket: &CallbackTicket,
        seq: u64,
        client: &SharedClient,
        reply: &Reply,
        action: ActionTableVerdict,
    ) -> ReplyVerdict {
        let authorized = self.authorized(client);
        self.verify_reply_authorized(ticket, seq, authorized, reply, action)
    }

    /// 编辑锁内/已持有客户端借用时用显式授权位验票。
    pub(crate) fn verify_reply_authorized(
        &self,
        ticket: &CallbackTicket,
        seq: u64,
        authorized: bool,
        reply: &Reply,
        action: ActionTableVerdict,
    ) -> ReplyVerdict {
        let local = self.local_view(authorized);
        let view = ReplyView::from_reply(reply, self.wire_incarnation.get());
        verify_reply(ticket, seq, self.last_seq.get(), &local, &view, action)
    }

    /// 记录本次出站票与应答序号;被拒的应答也推进序号上界,避免重放。
    pub(crate) fn note_ticket(&self, ticket: CallbackTicket, seq: u64) {
        if seq > self.last_seq.get() {
            self.last_seq.set(seq);
        }
        *self.last_ticket.borrow_mut() = Some((ticket, seq));
    }

    /// 取最近一张出站票;应用阶段验票用。
    pub(crate) fn take_ticket(&self) -> Option<(CallbackTicket, u64)> {
        *self.last_ticket.borrow()
    }

    /// 进入按键回调。同一线程重入返回 false;守卫在 drop 时归还。
    pub(crate) fn key_enter(&self) -> bool {
        self.reentry.borrow_mut().enter()
    }

    pub(crate) fn key_leave(&self) {
        self.reentry.borrow_mut().leave();
    }

    /// 记一笔 Uncertain:原 seq 留给下一轮 Sync 核实,绝不猜测重打。
    pub(crate) fn note_uncertain(&self, seq: u64, kind: CallbackKind) {
        let document = self
            .last_context
            .borrow()
            .as_ref()
            .map(|context| context.as_raw() as usize)
            .unwrap_or(0);
        self.uncertain.borrow_mut().note(
            seq,
            self.wire_incarnation.get(),
            self.wire_focus_epoch.get(),
            document,
            kind,
        );
        self.consumed_unverified.set(true);
        log(&format!(
            "请求已写出未核实 seq={seq} 种类={kind:?} 阻断={}:留待 Sync 核实",
            self.uncertain.borrow().blocking()
        ));
    }

    /// 按原 seq 查同一内存回执。只有确认未应用且原文档仍活才补交一次。
    /// 返回需要补交的 Sync 序号(仅 Sync 可无正文重放)。
    pub(crate) fn resolve_uncertain(&self, client: &mut Client) -> Vec<u64> {
        let open = self.uncertain.borrow().open();
        if open.is_empty() {
            return Vec::new();
        }
        let document_alive = self.last_context.borrow().is_some();
        let instance = self.wire_incarnation.get();
        let focus_epoch = self.wire_focus_epoch.get();
        let mut resubmit = Vec::new();
        let current_document = self
            .last_context
            .borrow()
            .as_ref()
            .map(|context| context.as_raw() as usize)
            .unwrap_or(0);
        for (seq, kind, _attempts, document) in open {
            // 原文档已切换:回执再完整也不能据此补交或报成功。
            let document_alive = document_alive && document != 0 && document == current_document;
            let receipt = match client.take_envelope(seq) {
                Some(envelope) if envelope.reply.is_some() => Receipt::Applied,
                Some(envelope)
                    if envelope.frame_bytes > 0
                        && envelope.written_bytes == envelope.frame_bytes =>
                {
                    Receipt::SubmittedUnknown
                }
                Some(_) => Receipt::NotApplied { document_alive },
                None => Receipt::Missing,
            };
            let resolution = self.uncertain.borrow_mut().settle(
                seq,
                receipt,
                instance,
                focus_epoch,
                document_alive,
            );
            match resolution {
                Resolution::Confirmed => log(&format!("待核 seq={seq} 服务端确认已应用:不学习")),
                Resolution::Resubmitted => {
                    if kind == CallbackKind::Sync {
                        // Sync 没有正文,可安全补交一次;Key 无法重建,只留失败。
                        resubmit.push(seq);
                    } else {
                        self.uncertain
                            .borrow_mut()
                            .unresolve(seq, "非 Sync 无法补交");
                        log(&format!("待核 seq={seq} 种类={kind:?} 无法补交:计失败"));
                    }
                }
                Resolution::Unresolved(reason) => log(&format!(
                    "待核 seq={seq} 无证据 reason={reason}:计失败,阻断透传"
                )),
                Resolution::AlreadySettled => {}
            }
        }
        resubmit
    }

    /// 焦点/文档切换:旧文档的未决请求一律计入失败分母。
    pub(crate) fn abandon_uncertain(&self) {
        let abandoned = self.uncertain.borrow_mut().abandon("文档切换");
        if abandoned > 0 {
            log(&format!("{abandoned} 个未决请求计入失败"));
        }
    }

    /// 取走「已消费待核实」标记。按键线程据此吃掉该键而不是本地透传。
    pub(crate) fn take_consumed_unverified(&self) -> bool {
        self.consumed_unverified.replace(false)
    }

    /// 把一批写回证明放进有界异步队列。队满顶掉的最老批次按「不学」处理。
    pub(crate) fn queue_ack(&self, ack: Option<lueying_protocol::CommitAckBatch>) -> bool {
        let Some(ack) = ack else {
            return false;
        };
        if self.paired_keys.get() {
            if self.anchor.get().is_some() && !self.receipts.borrow().iter().any(|op|matches!(op,lueying_protocol::v1::Operation::Applied{meta,..} if meta.batch_id==ack.batch_id && meta.incarnation==ack.incarnation)){
                self.cancel_range();
            }
            return true;
        }
        let result = self
            .pending_acks
            .borrow_mut()
            .enqueue(ack, crate::client::now_ms());
        if result.evicted > 0 {
            log(&format!(
                "ACK 队列已满,丢弃 {} 批(不学),累计 {}",
                result.evicted,
                self.pending_acks.borrow().dropped_total()
            ));
        }
        result.queued
    }

    /// 写前登记一批提交:先核会话实例/焦点代/文档锚点/写入范围/批次号,
    /// 返回是否允许写文档与可用的账本 token。真正的权威校验在编辑会话里
    /// 用同一账本再核一次。
    pub(crate) fn plan_commit(
        &self,
        reply: &Reply,
        commit: &str,
        context: &ITfContext,
        allow_stale_context: bool,
        page: PageDecision,
    ) -> CommitPlan {
        let mut plan = CommitPlan {
            write_commit: true,
            ..CommitPlan::default()
        };
        // 页代裁决最先:Stale/Reorder 连 v3/v4 的无批次正文也不能写。
        let page_rejected = matches!(page, PageDecision::Stale | PageDecision::Reorder);
        if page_rejected {
            plan.write_commit = false;
            plan.learning_blocked = true;
            plan.settled = true;
            plan.reason = "页代已拒";
            return plan;
        }
        let Some(meta) = reply.commit_batch else {
            // v3/v4 应答没有批次身份:照常上屏,不存在学习路径。
            return plan;
        };
        let Some(observed) = self.ledger.borrow_mut().observe(
            Some(meta),
            &reply.commit_parts,
            commit,
            self.session,
            crate::client::now_ms(),
        ) else {
            // 有批次但没有任何可确认片段:页代已过则只上屏不学习。
            if matches!(page, PageDecision::Duplicate) {
                plan.write_commit = false;
                plan.settled = true;
                plan.reason = "重复页无可核实片段";
            }
            return plan;
        };
        plan.reason = observed.reason;
        // Duplicate 只允许核实已登记的原批,不接纳这一页新签发的批次。
        let duplicate_with_new_batch =
            matches!(page, PageDecision::Duplicate) && observed.gate == BatchGate::New;
        if duplicate_with_new_batch {
            // 同页重复不允许新签发的批次落地;回一次 Stale,旧批仍只核原批。
            plan.write_commit = false;
            plan.learning_blocked = true;
            plan.settled = true;
            plan.reason = "重复页携新批";
            plan.reject_ack = match observed.token {
                Some(token) => self
                    .ledger
                    .borrow_mut()
                    .reject(token, crate::writeback::WriteExecution::Stale),
                None => observed.ack,
            };
            return plan;
        }
        match observed.gate {
            BatchGate::New | BatchGate::Retry => {
                plan.token = observed.token;
            }
            BatchGate::AlreadyApplied | BatchGate::InFlight => {
                // 同批次已经写过/正在写:绝不再写第二遍,也不再补证明。
                plan.write_commit = false;
                plan.settled = true;
            }
            BatchGate::Rejected => {
                // 范围不一致时正文仍是用户提交,可以上屏但不学习;
                // 旧实例/旧文档/已判旧的批次则连正文都不写。
                plan.write_commit = observed.text_safe;
                plan.learning_blocked = true;
                plan.reject_ack = observed.ack;
                plan.settled = true;
            }
        }
        if !plan.write_commit {
            return plan;
        }
        let expected_utf16: u32 = reply
            .commit_parts
            .iter()
            .map(|part| part.utf16_len)
            .fold(0u32, |acc, len| acc.saturating_add(len));
        let anchor = WriteAnchor {
            session: self.session,
            batch_session: meta.session,
            incarnation: self.wire_incarnation.get(),
            batch_incarnation: meta.incarnation,
            known_incarnation: self.wire_incarnation.get(),
            focus_epoch: self.wire_focus_epoch.get(),
            batch_focus_epoch: meta.focus_epoch,
            context: context.as_raw() as usize,
            live_context: self
                .last_context
                .borrow()
                .as_ref()
                .map(|current| current.as_raw() as usize),
            allow_stale_context,
            expected_utf16,
            actual_utf16: commit.encode_utf16().count().try_into().unwrap_or(u32::MAX),
        };
        match validate_anchor(&anchor) {
            AnchorVerdict::Ready => {}
            AnchorVerdict::RangeMismatch => {
                // 范围对不上:可以上屏,但绝不学习。
                plan.learning_blocked = true;
                plan.settled = true;
                if let Some(token) = plan.token.take() {
                    plan.reject_ack = self
                        .ledger
                        .borrow_mut()
                        .reject(token, crate::writeback::WriteExecution::Ambiguous);
                }
            }
            AnchorVerdict::Stale(reason) => {
                // 旧文档/旧实例:不写正文,回旧证明。
                plan.write_commit = false;
                plan.learning_blocked = true;
                plan.settled = true;
                plan.reason = reason;
                if let Some(token) = plan.token.take() {
                    plan.reject_ack = self
                        .ledger
                        .borrow_mut()
                        .reject(token, crate::writeback::WriteExecution::Stale);
                }
            }
        }
        plan
    }

    /// 领一个同代次内单调递增的采集序号。
    pub(crate) fn next_context_sequence(&self) -> u64 {
        let next = self.context_sequence.get().wrapping_add(1);
        self.context_sequence.set(next);
        next
    }

    /// 记下中/英,写系统模式 compartment,再让语言栏重绘(只在变化时通知)。
    pub(crate) fn set_chinese(&self, chinese: bool) {
        if self.chinese.replace(chinese) == chinese {
            return;
        }
        self.write_indicator();
        self.refresh_langbar();
    }

    /// 记下全角/半角并写系统转换模式;语言栏图标只关心中/英,不必重绘。
    pub(crate) fn set_fullwidth(&self, fullwidth: bool) {
        if self.fullwidth.replace(fullwidth) == fullwidth {
            return;
        }
        self.write_indicator();
    }

    /// 把中/英与全/半写回系统 compartment;写的时候屏蔽自己的 OnChange 回声。
    fn write_indicator(&self) {
        if let Some(thread_mgr) = self.thread_mgr.borrow().as_ref() {
            let previous = self.mode_writing.replace(true);
            crate::mode::write_indicator(
                thread_mgr,
                self.tid.get(),
                self.chinese.get(),
                self.fullwidth.get(),
            );
            self.mode_writing.set(previous);
        }
    }

    /// Caps Lock 等外部状态变了、但中/英没变时也要刷新图标。
    pub(crate) fn refresh_langbar(&self) {
        if let Some(sink) = self.langbar_sink.borrow().as_ref() {
            let flags = TF_LBI_ICON | TF_LBI_TEXT | TF_LBI_TOOLTIP;
            unsafe {
                let _ = sink.OnUpdate(flags);
            }
        }
    }
}

pub(crate) type SharedClient = Rc<RefCell<Option<Client>>>;

/// TestKeyDown 缓存、待 KeyDown 写文档的应答。
struct Pending {
    paired: Option<(u64, lueying_protocol::v1::Operation)>,
    context: ITfContext,
    reply: Reply,
    /// 产生这条应答的虚拟键;OnKeyDown 必须对得上才应用。
    vk: u32,
    /// 只消费按键,不写文档(Shift+Space 切全角)。
    consume_only: bool,
}

#[implement(
    ITfTextInputProcessor,
    ITfTextInputProcessorEx,
    ITfKeyEventSink,
    ITfThreadFocusSink,
    ITfDisplayAttributeProvider,
    ITfFunctionProvider,
    ITfTextLayoutSink,
    ITfTextEditSink,
    Agile = false
)]
pub(crate) struct TextService {
    state: ApartmentState<TextServiceState>,
}

struct TextServiceState {
    thread_mgr: RefCell<Option<ITfThreadMgr>>,
    client_id: Cell<u32>,
    client: SharedClient,
    shared: Rc<Shared>,
    tap: KeyTap,
    pending: RefCell<Option<Pending>>,
    source: RefCell<Option<ITfSource>>,
    focus_cookie: Cell<u32>,
    /// 中/英语言栏按钮;激活时登记,停用时移除。
    langbar: RefCell<Option<ITfLangBarItemButton>>,
    /// 系统模式 compartment 的监听;停用时撤销。
    mode_advice: RefCell<crate::mode::Advice>,
    /// 向 TSF 登记 Function Provider 的通道;Chromium/QQNT 据此识别为完整 IME。
    function_source: RefCell<Option<ITfSourceSingle>>,
    /// 当前输入框的布局监听;宿主滚动时重摆候选窗。
    edits: RefCell<Option<(ITfSource, u32)>>,
    layout: RefCell<Option<(ITfContext, ITfSource, u32)>>,
    /// Caps Lock 亮起前的模式,灭灯后恢复。
    caps_restore: Cell<Option<bool>>,
    /// 上一次处理过的 Caps Lock 状态;TestKeyUp 与 KeyUp 可能都到达,
    /// 同一状态只处理一次,避免灭灯时第二次默认回中文。
    caps_seen: Cell<Option<bool>>,
    /// 组句期间的停顿轮询定时器;停用时自动停表。
    poll: RefCell<Option<crate::poll::PollTimer>>,
    /// 已注册的保留键;停用时按同一定义撤销。
    preserved: Cell<Option<TF_PRESERVEDKEY>>,
    /// 安全桌面(TF_TMAE_SECUREMODE):不组句、不学习、不弹候选窗。
    secure: Cell<bool>,
}

fn host_app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

impl TextService {
    pub(crate) fn new() -> Self {
        Self {
            state: ApartmentState::new(TextServiceState::new()),
        }
    }
}

impl TextServiceState {
    fn new() -> Self {
        // 线程号只在进程内唯一;不同宿主进程的线程号会重复,必须带上进程号。
        let session = (u64::from(unsafe { GetCurrentProcessId() }) << 32)
            | u64::from(unsafe { GetCurrentThreadId() });
        let service = Self {
            thread_mgr: RefCell::new(None),
            client_id: Cell::new(0),
            client: Rc::new(RefCell::new(None)),
            shared: Rc::new(Shared {
                composition: RefCell::new(None),
                composition_context: RefCell::new(None),
                preedit: RefCell::new(String::new()),
                last_context: RefCell::new(None),
                revision: Cell::new(0),
                input_active: Cell::new(false),
                pending_writes: Cell::new(0),
                input_focus: Cell::new(None),
                context_epoch: Cell::new(0),
                context_sequence: Cell::new(0),
                session,
                tid: Cell::new(0),
                chinese: Cell::new(true),
                fullwidth: Cell::new(false),
                thread_mgr: RefCell::new(None),
                mode_writing: Cell::new(false),
                langbar_sink: RefCell::new(None),
                ui_mgr: RefCell::new(None),
                ui_id: Cell::new(crate::ui_element::UI_ID_NONE),
                ui_host_draws: Cell::new(false),
                caret_pending: Cell::new(None),
                caret_generation: Cell::new(0),
                context_transitory: Cell::new(false),
                caret_anchor: RefCell::new(Default::default()),
                caret_delivered: Cell::new(None),
                ui_snapshot: RefCell::new(crate::ui_element::Snapshot::default()),
                pending_acks: RefCell::new(AckQueue::default()),
                seal: RefCell::new(PageSeal::default()),
                ledger: RefCell::new(CommitLedger::new()),
                paired_keys: Cell::new(false),
                anchor: Cell::new(None),
                receipts: RefCell::default(),
                tracked: RefCell::default(),
                key_sequence: Cell::new(0),
                consumed_unverified: std::cell::Cell::new(false),
                wire_incarnation: std::cell::Cell::new(0),
                wire_focus_epoch: std::cell::Cell::new(0),
                connection_epoch: Cell::new(1),
                clock: RefCell::new(None),
                last_ticket: RefCell::new(None),
                last_seq: Cell::new(0),
                privacy: Cell::new(ProbePrivacy::Unknown),
                uncertain: RefCell::new(UncertainBook::default()),
                reentry: RefCell::new(crate::writeback::ReentryGate::default()),
            }),
            tap: KeyTap::new(),
            pending: RefCell::new(None),
            source: RefCell::new(None),
            focus_cookie: Cell::new(0),
            langbar: RefCell::new(None),
            mode_advice: RefCell::new(Vec::new()),
            function_source: RefCell::new(None),
            edits: RefCell::new(None),
            layout: RefCell::new(None),
            caps_restore: Cell::new(None),
            caps_seen: Cell::new(None),
            poll: RefCell::new(None),
            preserved: Cell::new(None),
            secure: Cell::new(false),
        };
        // COM 对象活着时不能让 DllCanUnloadNow 放行卸载。
        crate::lock_module();
        service
    }

    fn mapped_key(&self, vk: u32, scan: u32) -> Option<(lueying_protocol::KeyMsg, u16)> {
        // 安全桌面里全部直通:密码/凭据不能进入组句、学习或候选窗。
        // Alt 组合一律归应用;Ctrl 只放行按音节编辑的四个键,其余快捷键
        // (Ctrl+C/V/A/Z 等)不经过输入法。
        if self.secure.get() || keys::caps_on() || keys::alt_down() || keys::win_down() {
            return None;
        }
        let ctrl = keys::ctrl_down();
        if ctrl && !keys::is_segment_key(vk) {
            return None;
        }
        let shift = keys::shift_down();
        let key = keys::vk_to_key(vk, scan, shift, ctrl)?;
        Some((key, u16::from(shift) | (u16::from(ctrl) << 1)))
    }

    /// 发请求(懒连接 + 退避);连上时先 Hello。
    fn request(&self, req: Request) -> Option<Reply> {
        request_with(&self.client, &self.shared, req)
    }

    /// 把应答里的中英与全半角同步到语言栏状态。
    fn adopt_mode(&self, reply: &Reply) {
        self.shared.set_chinese(reply.chinese);
        self.shared.set_fullwidth(reply.fullwidth);
    }

    /// 统一验票:回包必须先过这里,之后才允许改 `Shared`。
    fn verify_reply_now(&self, reply: &Reply) -> ReplyVerdict {
        let action = validate_action_table(reply);
        match self.shared.take_ticket() {
            Some((ticket, seq)) => {
                let verdict = self
                    .shared
                    .verify_reply(&ticket, seq, &self.client, reply, action);
                if matches!(verdict, ReplyVerdict::Reject(_)) {
                    log(&format!(
                        "回包验票拒绝 seq={seq} reason={} 提交段={}",
                        verdict.reason(),
                        crate::logfmt::commit_count(&reply.commits)
                    ));
                }
                verdict
            }
            None => ReplyVerdict::Reject(crate::writeback::RejectScope::all("缺少出站票")),
        }
    }

    /// 记下这个键待应用的应答;OnKeyDown 按虚拟键取回后写进文档。
    /// 返回 false 表示验票未过,调用方不得消费这个键。
    fn remember(&self, context: &ITfContext, reply: Reply, vk: u32, consume_only: bool) -> bool {
        let verdict = self.verify_reply_now(&reply);
        if !verdict.allows_global() {
            return false;
        }
        *self.shared.last_context.borrow_mut() = Some(context.clone());
        // 只消费不改文档的动作(Shift+Space 切全角)没有后续编辑会话,
        // 在这里就把这一页并进统一封页代,轮询必须把它当重复页。
        if consume_only {
            let incarnation = self.shared.note_instance(&reply);
            let identity = PageIdentity::from_reply(
                &reply,
                self.shared.session,
                incarnation,
                self.client_id.get(),
                self.shared.revision.get(),
            );
            self.shared.seal.borrow_mut().observe(identity);
        }
        *self.pending.borrow_mut() = Some(Pending {
            paired: None,
            context: context.clone(),
            reply,
            vk,
            consume_only,
        });
        true
    }

    /// 首个键回包封页:先统一验票,再改 `Shared`;与轮询 `Sync` 共用封页代。
    /// 返回验票结论与页代裁决;被拒时绝不推进实例/修订。
    fn seal_reply(&self, reply: &Reply) -> (ReplyVerdict, PageDecision) {
        let action = validate_action_table(reply);
        let Some((ticket, seq)) = self.shared.take_ticket() else {
            return (
                ReplyVerdict::Reject(crate::writeback::RejectScope::all("缺少出站票")),
                PageDecision::Stale,
            );
        };
        let verdict = self
            .shared
            .verify_reply(&ticket, seq, &self.client, reply, action);
        if let ReplyVerdict::Reject(scope) = verdict {
            log(&format!(
                "回包未通过统一验票 seq={seq} reason={} 提交段={}",
                scope.reason,
                crate::logfmt::commit_count(&reply.commits)
            ));
            return (verdict, PageDecision::Stale);
        }
        let incarnation = self.shared.note_instance(reply);
        // 新按键让任何在途的停顿写回失效,也天然开启一个输入代次。
        self.shared.touch();
        let identity = PageIdentity::from_reply(
            reply,
            self.shared.session,
            incarnation,
            self.client_id.get(),
            self.shared.revision.get(),
        );
        let decision = self.shared.seal.borrow_mut().observe(identity);
        (verdict, decision)
    }

    /// 把应答写进文档(异步编辑会话,会话里量光标报给 Server 摆候选窗)。
    fn apply(&self, context: &ITfContext, reply: &Reply, key: Option<u32>) {
        // 编辑会话之外先把上一批写回证明搬进有界异步队列(纯内存,不往返)。
        crate::client::flush_commit_acks(&self.shared, &self.client);
        let (verdict, decision) = self.seal_reply(reply);
        let verdict = verdict.with_page(decision, self.shared.seal.borrow().sealed_batch());
        if verdict.allows_global() {
            self.adopt_mode(reply);
        }
        if decision.applied() && verdict.commits_allowed() {
            self.shared.input_active.set(!reply.preedit.is_empty());
            crate::ui_element::sync(&self.shared, &self.client, reply);
        } else {
            // 首个键回包也可能落后于已封页;候选不落地,提交另由账本裁定。
            log(&format!(
                "键回包未通过封页 code={} 验票={} 提交段={}",
                decision.reason(),
                verdict.reason(),
                crate::logfmt::commit_count(&reply.commits)
            ));
        }
        let commit: String = reply.commits.concat();
        let page = if verdict.commits_allowed() {
            decision
        } else {
            PageDecision::Stale
        };
        let plan = self
            .shared
            .plan_commit(reply, &commit, context, false, page);
        if !plan.write_commit {
            log(&format!(
                "提交未写文档 reason={} 段数={}",
                plan.reason,
                crate::logfmt::commit_parts(Some(&commit))
            ));
        }
        let _ = self.shared.queue_ack(plan.reject_ack);
        if plan.learning_blocked {
            // 只上屏不学习:范围不一致或旧实例/旧文档。
            log(&format!("本批提交不学习 reason={}", plan.reason));
        }
        // 没有文档改动且当前没有组句(例如纯模式切换):不要再排一个空编辑会话,
        // 它会与紧接着的组句写回竞争,延迟执行时把新组句结束掉。
        if commit.is_empty() && reply.preedit.is_empty() && !self.shared.composing() {
            return;
        }
        let write_commit = plan.write_commit && !commit.is_empty();
        // Stale/Reorder/Duplicate 不得写回内联文本;只有新封页才允许。
        let preedit = if decision.applied() && verdict.preedit_allowed() {
            reply.preedit.clone()
        } else {
            String::new()
        };
        // Esc 或退格清空拼音时也要结束旧组句，否则下一键会继续沿用旧左文。
        if !write_commit
            && preedit.is_empty()
            && !(commit.is_empty() && decision.applied() && verdict.preedit_allowed())
        {
            return;
        }
        if let Err(error) = edit::request_update(
            context,
            self.client_id.get(),
            self.shared.session,
            self.shared.clone(),
            self.client.clone(),
            edit::Write {
                commit: write_commit.then_some(commit),
                parts: reply.commit_parts.clone(),
                batch: reply.commit_batch,
                preedit,
                key,
                guard: None,
                allow_stale: false,
                token: plan.token,
                ack_settled: plan.settled,
            },
        ) {
            log(&format!("编辑会话请求失败: {error}"));
        }
    }

    /// 失焦落定:应答可能在新输入框的按键之后才执行,只上屏、不改新组句。
    fn apply_stale(&self, context: &ITfContext, reply: &Reply) {
        crate::client::flush_commit_acks(&self.shared, &self.client);
        let (verdict, decision) = self.seal_reply(reply);
        let verdict = verdict.with_page(decision, self.shared.seal.borrow().sealed_batch());
        if verdict.allows_global() {
            self.adopt_mode(reply);
        }
        if !verdict.commits_allowed() {
            log(&format!(
                "失焦落定未通过验票 reason={} 提交段={}",
                verdict.reason(),
                crate::logfmt::commit_count(&reply.commits)
            ));
            return;
        }
        let commit = reply.commits.concat();
        if commit.is_empty() {
            return;
        }
        let page = if verdict.commits_allowed() {
            decision
        } else {
            PageDecision::Stale
        };
        let plan = self.shared.plan_commit(reply, &commit, context, true, page);
        let _ = self.shared.queue_ack(plan.reject_ack);
        if !plan.write_commit {
            log(&format!("失焦落定按旧证据丢弃 reason={}", plan.reason));
            return;
        }
        if let Err(error) = edit::request_update(
            context,
            self.client_id.get(),
            self.shared.session,
            self.shared.clone(),
            self.client.clone(),
            edit::Write {
                commit: Some(commit),
                parts: reply.commit_parts.clone(),
                batch: reply.commit_batch,
                preedit: String::new(),
                key: None,
                guard: None,
                allow_stale: true,
                token: plan.token,
                ack_settled: plan.settled,
            },
        ) {
            log(&format!("失焦落定请求失败: {error}"));
        }
    }

    /// 全局模式快捷键(保留键 Ctrl+.、全/半角、中英切换、大写锁定)的隐私门。
    ///
    /// 这些快捷键不读宿主正文、不采集个人数据,只在明确私密(密码/PIN/
    /// IS_PRIVATE/禁用键盘,分类阶段落到 Private)、安全桌面或探针失败时拒绝;
    /// ContextOnly/Unknown(缺 InputScope、RichEdit、未核实框)与无上文
    /// 基础组句同级放行,不再要求 Normal——后者曾让真实 RichEdit 上的
    /// Ctrl+. 在探针已通过的情况下被静默拦掉。
    fn shortcut_allowed(&self, context: &ITfContext) -> bool {
        if self.secure.get() {
            return false;
        }
        let epoch = self.shared.context_epoch.get();
        let observed = crate::context_probe::shortcut_privacy(context, &self.shared, &self.client);
        if let Some(privacy) = observed
            && crate::privacy::allows_global_shortcut(privacy)
        {
            return true;
        }
        if epoch == self.shared.context_epoch.get() {
            self.discard_input(observed.unwrap_or(ProbePrivacy::Unknown));
        }
        false
    }

    /// 明确私密、同步失败或文档切换时，只送失效状态，不送该键或任何窗口信息。
    fn discard_input(&self, privacy: ProbePrivacy) {
        self.pending.borrow_mut().take();
        invalidate_input(&self.shared, &self.client, privacy);
    }
}

pub(crate) fn invalidate_input(shared: &Rc<Shared>, client: &SharedClient, privacy: ProbePrivacy) {
    let notify = shared.input_focus.get().is_some()
        || !shared.receipts.borrow().is_empty()
        || shared.privacy.get() != privacy;
    shared.bump_context_epoch();
    shared.touch();
    shared.last_context.borrow_mut().take();
    edit::clear_composition(shared);
    shared.privacy.set(privacy);
    if notify {
        let mut guard = client.borrow_mut();
        if let Some(connection) = guard.as_mut()
            && connection
                .round_trip(&Request::Context {
                    session: shared.session,
                    payload: lueying_protocol::ContextPayload {
                        privacy,
                        epoch: shared.context_epoch.get(),
                        sequence: shared.next_context_sequence(),
                        ..Default::default()
                    },
                })
                .is_none()
        {
            // 失效消息未被确认，旧连接不能再处理输入。
            *guard = None;
        }
    }
    crate::ui_element::end(shared, client);
}

impl Drop for TextServiceState {
    fn drop(&mut self) {
        crate::unlock_module();
    }
}

/// 回调类别与预算。首个相关回调据此建立绝对截止。
fn callback_budget(req: &Request) -> (CallbackKind, u64) {
    match req {
        Request::V1 { .. }
        | Request::Key { .. }
        | Request::ToggleFullwidth { .. }
        | Request::ToggleMode { .. } => {
            (CallbackKind::Key, crate::writeback::KEY_CALLBACK_BUDGET_MS)
        }
        Request::Sync { .. } => (
            CallbackKind::Sync,
            crate::writeback::SYNC_CALLBACK_BUDGET_MS,
        ),
        Request::Context { .. } => (
            CallbackKind::Context,
            crate::writeback::CONTROL_CALLBACK_BUDGET_MS,
        ),
        Request::Focus { .. } => (
            CallbackKind::Focus,
            crate::writeback::CONTROL_CALLBACK_BUDGET_MS,
        ),
        Request::SetMode { .. }
        | Request::SetFullwidth { .. }
        | Request::CompositionTerminated { .. }
        | Request::Caret { .. } => (
            CallbackKind::Mode,
            crate::writeback::CONTROL_CALLBACK_BUDGET_MS,
        ),
        _ => (
            CallbackKind::Control,
            crate::writeback::CONTROL_CALLBACK_BUDGET_MS,
        ),
    }
}

fn ensure_connected(client: &SharedClient, shared: &Shared) {
    // Hello 的应答带全局中/英状态;先放开连接锁再写 compartment,
    // 因为 SetValue 可能同步回调 OnChange,回调里还要借同一个客户端。
    let hello_chinese =
        {
            let mut guard = client.borrow_mut();
            if guard
                .as_ref()
                .is_some_and(|c| !c.authorization().permits_outbound())
            {
                *guard = None;
            }
            if guard.is_none() {
                // 管道打开很快;连不上就直通这一键。拉起进程的节流在 client 内部,
                // 不能因为“刚试过”就让用户在接下来两秒里一直打不出中文。
                if let Some(mut new_client) = Client::connect() {
                    let hello = new_client.round_trip(&Request::Hello {
                        session: shared.session,
                        host: host_app_name(),
                    });
                    // Hello 没回来就别把连接留下:管道里可能还躺着它的应答,
                    // 下一次请求会把旧帧当成自己的回复。
                    shared.paired_keys.set(hello.as_ref().is_some_and(|r| {
                        r.publication_revision == lueying_protocol::v1::PAIRED_KEYS
                    }));
                    if hello.is_some() {
                        *guard = Some(new_client);
                        // 新连接:连接代递增,旧封页与旧序号一律作废。
                        shared.note_new_connection();
                    }
                    hello.map(|reply| (reply.chinese, reply.fullwidth))
                } else {
                    None
                }
            } else {
                None
            }
        };
    if let Some((chinese, fullwidth)) = hello_chinese {
        shared.set_chinese(chinese);
        shared.set_fullwidth(fullwidth);
    }
}

/// 懒连接 + Hello;语言栏按钮也走这条路,连接状态与会话号只有一份。
///
/// 首个相关回调先建立绝对截止,本次请求与同一输入意图内的失焦落定共用它;
/// 回包带出站票(连接/实例/序号),应用阶段必须先过统一验票再改 `Shared`。
pub(crate) fn request_with(client: &SharedClient, shared: &Shared, req: Request) -> Option<Reply> {
    // 每次请求前清掉上一次的「已消费待核实」标记;只有本次失败才重新置位。
    shared.consumed_unverified.set(false);
    // 只有真正由本键触发的请求才需要「已消费待核实」保护。
    let carries_key = matches!(
        &req,
        Request::V1 { .. }
            | Request::Key { .. }
            | Request::ToggleFullwidth { .. }
            | Request::ToggleMode { .. }
            | Request::SetMode { .. }
            | Request::SetFullwidth { .. }
    );
    let (kind, budget) = callback_budget(&req);
    // 按键只能沿用本次范围核验的连接，重连留给下一次预演。
    if !matches!(
        req,
        Request::V1 {
            op: lueying_protocol::v1::Operation::Key { .. },
            ..
        }
    ) {
        ensure_connected(client, shared);
    }
    let ticket = shared.begin_callback(kind, budget);
    let mut guard = client.borrow_mut();
    let connection = guard.as_mut()?;
    // 首次连接/重连可能发生在本次请求内:票据必须带新的连接代。
    let mut ticket = ticket;
    ticket.connection = shared.connection_epoch.get();
    let remaining = ticket.remaining_ms(crate::client::now_ms()).max(1);
    let deadline = Instant::now() + Duration::from_millis(remaining);
    // 键/模式/焦点请求都在编辑锁之外;配对写回只经 V1 Applied 确认。
    // Only a successful Hello can enable paired events. Never retry an
    // acceptance against a new Legacy connection.
    let req = match req {
        Request::V1 {
            session,
            op:
                lueying_protocol::v1::Operation::Key {
                    test: true, key, ..
                },
        } if !shared.paired_keys.get() => Request::Key { session, key },
        Request::V1 {
            op: lueying_protocol::v1::Operation::Key { test: false, .. },
            ..
        } if !shared.paired_keys.get() => return None,
        other => other,
    };
    match connection.request_until(&req, deadline) {
        crate::client::Outcome::Reply { seq, reply } => {
            shared.note_ticket(ticket, seq);
            Some(reply)
        }
        crate::client::Outcome::NotSubmitted => {
            // 明确未提交:绝不阻断本地透传,连接保留。
            None
        }
        crate::client::Outcome::Uncertain { seq } => {
            // 已越过提交边界但拿不到完整应答:吃掉该键,按原 seq 留待核实。
            *guard = None;
            crate::client::note_disconnect();
            shared.note_uncertain(seq, kind);
            if carries_key {
                log("按键已写出但应答未核实:吃掉该键,禁止本地重打");
            }
            None
        }
    }
}

/// 用最近一次按键的上下文写回应答(语言栏、系统模式切换走这条路)。
///
/// 回包先验连接/实例/序号/意图/页代/动作全表/隐私/焦点代,通过后才改
/// `Shared`;Stale/Reorder 同时拒 UI、preedit 与同批新提交。
pub(crate) fn apply_reply(shared: &Rc<Shared>, client: &SharedClient, reply: &Reply) {
    crate::client::flush_commit_acks(shared, client);
    let action = validate_action_table(reply);
    let (verdict, decision) = match shared.take_ticket() {
        Some((ticket, seq)) => {
            let verdict = shared.verify_reply(&ticket, seq, client, reply, action);
            if let ReplyVerdict::Reject(scope) = verdict {
                log(&format!(
                    "模式回包未通过验票 seq={seq} reason={} 提交段={}",
                    scope.reason,
                    crate::logfmt::commit_count(&reply.commits)
                ));
                (verdict, PageDecision::Stale)
            } else {
                let incarnation = shared.note_instance(reply);
                shared.touch();
                let decision = shared.seal.borrow_mut().observe(PageIdentity::from_reply(
                    reply,
                    shared.session,
                    incarnation,
                    shared.tid.get(),
                    shared.revision.get(),
                ));
                (verdict, decision)
            }
        }
        None => (
            ReplyVerdict::Reject(crate::writeback::RejectScope::all("缺少出站票")),
            PageDecision::Stale,
        ),
    };
    let verdict = verdict.with_page(decision, shared.seal.borrow().sealed_batch());
    if verdict.allows_global() {
        shared.set_chinese(reply.chinese);
        shared.set_fullwidth(reply.fullwidth);
    }
    if decision.applied() && verdict.commits_allowed() {
        shared.input_active.set(!reply.preedit.is_empty());
        crate::ui_element::sync(shared, client, reply);
    }
    let commit = reply.commits.concat();
    if commit.is_empty() && reply.preedit.is_empty() && !shared.composing() {
        return;
    }
    let Some(context) = shared.last_context.borrow().clone() else {
        return;
    };
    let page = if verdict.commits_allowed() {
        decision
    } else {
        PageDecision::Stale
    };
    let plan = shared.plan_commit(reply, &commit, &context, false, page);
    let _ = shared.queue_ack(plan.reject_ack);
    if plan.learning_blocked {
        log(&format!("模式切换提交不学习 reason={}", plan.reason));
    }
    let write_commit = plan.write_commit && !commit.is_empty();
    let preedit = if decision.applied() && verdict.preedit_allowed() {
        reply.preedit.clone()
    } else {
        String::new()
    };
    if !write_commit
        && preedit.is_empty()
        && !(commit.is_empty() && decision.applied() && verdict.preedit_allowed())
    {
        return;
    }
    if let Err(error) = edit::request_update(
        &context,
        shared.tid.get(),
        shared.session,
        shared.clone(),
        Rc::clone(client),
        edit::Write {
            commit: write_commit.then_some(commit),
            parts: reply.commit_parts.clone(),
            batch: reply.commit_batch,
            preedit,
            key: None,
            guard: None,
            allow_stale: false,
            token: plan.token,
            ack_settled: plan.settled,
        },
    ) {
        log(&format!("模式切换写文档失败: {error}"));
    }
}

impl TextServiceState {
    /// 监听当前输入框的布局变化;滚动或改窗口大小时候选窗跟着光标重摆。
    fn advise_layout(&self, object: &TextService_Impl) {
        self.unadvise_layout();
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(doc) = (unsafe { thread_mgr.GetFocus() }) else {
            return;
        };
        let Ok(context) = (unsafe { doc.GetTop() }) else {
            return;
        };
        self.advise_layout_context(object, &context);
    }

    fn advise_layout_context(&self, object: &TextService_Impl, context: &ITfContext) {
        let Ok(source) = context.cast::<ITfSource>() else {
            return;
        };
        let identity = object.as_interface::<IUnknown>();
        if let Ok(cookie) = unsafe { source.AdviseSink(&ITfTextEditSink::IID, identity) } {
            *self.edits.borrow_mut() = Some((source.clone(), cookie));
        }
        if let Ok(cookie) = unsafe { source.AdviseSink(&ITfTextLayoutSink::IID, identity) } {
            *self.layout.borrow_mut() = Some((context.clone(), source, cookie));
            log("登记布局监听");
        }
    }

    fn unadvise_layout(&self) {
        if let Some((source, cookie)) = self.edits.borrow_mut().take() {
            unsafe {
                let _ = source.UnadviseSink(cookie);
            }
        }
        if let Some((_, source, cookie)) = self.layout.borrow_mut().take() {
            unsafe {
                let _ = source.UnadviseSink(cookie);
            }
        }
    }

    /// 焦点变化:失焦把敲了一半的拼音落定到最近上下文。
    /// `ITfKeyEventSink::OnSetFocus`(同应用换输入框)与线程焦点走同一条。
    fn focus_changed(&self, object: &TextService_Impl, focused: bool) {
        if self.secure.get() {
            return;
        }
        // 焦点变化前先发完上一批写回证明;旧批次会随 Focus 请求一起失效。
        crate::client::flush_commit_acks(&self.shared, &self.client);
        crate::ui_element::end(&self.shared, &self.client);
        if focused {
            self.advise_layout(object);
        } else {
            self.unadvise_layout();
        }
        self.shared.touch();
        self.shared.bump_context_epoch();
        // 焦点切换:旧文档的未决请求一律计入失败分母,封页与隐私重新开始。
        self.shared.abandon_uncertain();
        self.pending.borrow_mut().take();
        // Caps Lock 可能在别的窗口打开/关闭;拿到焦点时让语言栏重新取图标。
        self.shared.refresh_langbar();
        if let Some(reply) = self.request(Request::Focus {
            session: self.shared.session,
            focused,
        }) {
            if focused {
                // Focus 应答也走统一验票;只有通过才同步全局模式。
                let action = validate_action_table(&reply);
                let verdict = match self.shared.take_ticket() {
                    Some((ticket, seq)) => {
                        self.shared
                            .verify_reply(&ticket, seq, &self.client, &reply, action)
                    }
                    None => ReplyVerdict::Reject(crate::writeback::RejectScope::all("缺少出站票")),
                };
                if verdict.allows_global() {
                    self.shared.note_instance(&reply);
                    self.shared.set_chinese(reply.chinese);
                    self.shared.set_fullwidth(reply.fullwidth);
                } else {
                    log(&format!("Focus 应答未通过验票 reason={}", verdict.reason()));
                }
            } else if let Some(context) = self.shared.last_context.borrow().clone() {
                self.apply_stale(&context, &reply);
            } else {
                self.shared.set_chinese(reply.chinese);
                self.shared.set_fullwidth(reply.fullwidth);
            }
        }
        self.shared.last_context.borrow_mut().take();
        edit::clear_composition(&self.shared);
    }

    fn activate(&self, object: &TextService_Impl, ptim: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        let thread_mgr = ptim.ok()?.clone();
        let keystroke: ITfKeystrokeMgr = thread_mgr.cast()?;
        let sink = object.as_interface::<ITfKeyEventSink>();
        unsafe { keystroke.AdviseKeyEventSink(tid, sink, true)? };

        // Ctrl+. 由本输入法保留,应用即使也注册了同一快捷键也先到 TSF。
        let preserved = TF_PRESERVEDKEY {
            uVKey: VK_OEM_PERIOD,
            uModifiers: TF_MOD_CONTROL,
        };
        let description: Vec<u16> = "切换中文标点".encode_utf16().collect();
        match unsafe { keystroke.PreserveKey(tid, &GUID_PRESERVED_PUNCT, &preserved, &description) }
        {
            Ok(()) => self.preserved.set(Some(preserved)),
            Err(error) => log(&format!("注册保留键 Ctrl+. 失败: {error}")),
        }

        let source: ITfSource = thread_mgr.cast()?;
        let identity = object.as_interface::<IUnknown>();
        let cookie = unsafe { source.AdviseSink(&ITfThreadFocusSink::IID, identity)? };
        *self.source.borrow_mut() = Some(source);
        self.focus_cookie.set(cookie);

        self.client_id.set(tid);
        self.shared.tid.set(tid);
        // 先记下线程管理器,激活阶段的布局监听才有目标;否则要等第一次
        // 焦点回调才挂上,首次输入时滚动宿主不会跟随光标。
        *self.thread_mgr.borrow_mut() = Some(thread_mgr.clone());
        *self.shared.thread_mgr.borrow_mut() = Some(thread_mgr.clone());
        *self.shared.ui_mgr.borrow_mut() = thread_mgr.cast::<ITfUIElementMgr>().ok();
        // Chromium/QQNT 会检查本线程是否登记了 Function Provider;登记后
        // 才把 Ctrl+数字一类组合键完整交给输入法,不再与宿主抢。
        if let Ok(single) = thread_mgr.cast::<ITfSourceSingle>() {
            match unsafe { single.AdviseSingleSink(tid, &ITfFunctionProvider::IID, identity) } {
                Ok(()) => *self.function_source.borrow_mut() = Some(single),
                Err(error) => log(&format!("登记 Function Provider 失败: {error}")),
            }
        }
        // 激活时就把常驻 Server 拉起:词典/重排模型加载不占用首键时间。
        // 安全桌面不启动进程,也不为候选窗挂布局监听。
        if !self.secure.get() {
            crate::client::warm_server();
            crate::keyfeed::install(&keystroke);
            self.advise_layout(object);
        }
        // 激活时 Caps 已经亮着:记下当前模式,灭灯时恢复到它而不是默认中文。
        let caps = keys::caps_on();
        let caps_state = crate::caps::activate(caps, self.shared.chinese.get());
        self.caps_seen.set(caps_state.seen);
        self.caps_restore.set(caps_state.restore);
        if caps {
            // 大写锁定期间字母直通,实际是英文;语言栏先对齐,灭灯后再恢复。
            self.shared.set_chinese(false);
        }
        // 激活时先把系统指示器对齐当前模式,并确保键盘处于打开状态
        // (TSF 对关闭状态的输入法不派键);Focus 回调随后再跟 Server 的全局值。
        self.shared.mode_writing.set(true);
        crate::mode::write_indicator(
            &thread_mgr,
            tid,
            self.shared.chinese.get(),
            self.shared.fullwidth.get(),
        );
        crate::mode::open_keyboard(&thread_mgr, tid);
        self.shared.mode_writing.set(false);
        *self.poll.borrow_mut() = crate::poll::PollTimer::new(
            self.client.clone(),
            self.shared.clone(),
            tid,
            self.shared.session,
        );
        *self.mode_advice.borrow_mut() =
            crate::mode::advise(&thread_mgr, self.shared.clone(), self.client.clone());
        if let Some(button) =
            crate::langbar::add(self.shared.clone(), self.client.clone(), &thread_mgr)
        {
            self.langbar.borrow_mut().replace(button);
        }
        log(&format!("激活 tid={tid} session={}", self.shared.session));
        Ok(())
    }

    /// 抬键处理:Shift 单击切中英、Caps 同步。
    ///
    /// Shift/Caps 在 `OnTestKeyDown` 里就放行给应用,TSF 不会再调 `OnKeyUp`;
    /// 两个阶段都接上,状态判定本身幂等,重复到达不会二次切换。
    fn key_up(&self, pic: Ref<ITfContext>, vk: u32) -> Result<BOOL> {
        match catch_unwind(AssertUnwindSafe(|| {
            // 宿主可能只预演而没有下发 KeyDown;抬键后这份预演不再有效。
            let abandoned = self
                .pending
                .borrow_mut()
                .take_if(|p| p.vk == vk && p.paired.is_some());
            if abandoned.is_some() && !self.shared.input_in_progress() {
                self.discard_input(ProbePrivacy::Unknown);
            }
            // 安全桌面里不响应 Shift/Caps 模式切换。
            if self.secure.get() {
                return Ok(FALSE);
            }
            // CapsLock:大写锁定 = 临时英文;灭灯后回到亮灯前的模式。
            if keys::is_caps(vk) {
                let caps = keys::caps_on();
                let state = crate::caps::CapsState {
                    seen: self.caps_seen.get(),
                    restore: self.caps_restore.get(),
                };
                // TestKeyUp 与 KeyUp 都会到达;同一 Caps 状态只处理一次。
                // 关键:只有 SetMode 成功才消费这次状态,失败留待下一次抬键重试。
                let Some(plan) = crate::caps::plan(state, self.shared.chinese.get(), caps) else {
                    return Ok(FALSE);
                };
                if !pic.ok().is_ok_and(|ctx| self.shortcut_allowed(ctx)) {
                    return Ok(FALSE);
                }
                self.shared.touch();
                if let Some(reply) = self.request(Request::SetMode {
                    session: self.shared.session,
                    chinese: plan.chinese,
                }) {
                    let after = crate::caps::settle(state, plan, true);
                    self.caps_seen.set(after.seen);
                    self.caps_restore.set(after.restore);
                    // 组合中切大写要先把拼音原样落定。
                    if (!reply.commits.is_empty()
                        || !reply.preedit.is_empty()
                        || self.shared.composing())
                        && let Ok(context) = pic.ok()
                        && !crate::context::keyboard_disabled(context)
                    {
                        *self.shared.last_context.borrow_mut() = Some(context.clone());
                        self.apply(context, &reply, Some(vk));
                    } else {
                        let verdict = self.verify_reply_now(&reply);
                        if verdict.allows_global() {
                            self.shared.set_chinese(reply.chinese);
                            self.shared.set_fullwidth(reply.fullwidth);
                        } else {
                            log(&format!(
                                "SetMode 应答未通过验票 reason={}",
                                verdict.reason()
                            ));
                        }
                    }
                }
                // 已经是英文时 SetMode 不改变 chinese,但图标要从「英」变成「A」。
                self.shared.refresh_langbar();
                return Ok(FALSE);
            }
            // Shift 单击:切中英(组合中原样上屏再切,由 Server 引擎处理)。
            // Caps Lock 是临时的英文覆盖,熄灭前不响应单击切换,避免图标与
            // 实际上屏语言不一致。
            if self.tap.take_shift_tap(vk)
                && !keys::caps_on()
                && let Ok(context) = pic.ok()
                && self.shortcut_allowed(context)
                && let Some(reply) = self.request(Request::Key {
                    session: self.shared.session,
                    key: lueying_protocol::KeyMsg::Shift,
                })
            {
                log(&format!("Shift 单击 -> 中文={}", reply.chinese));
                *self.shared.last_context.borrow_mut() = Some(context.clone());
                self.apply(context, &reply, Some(vk));
            }
            Ok(FALSE)
        })) {
            Ok(result) => result,
            Err(_) => {
                log("抬键处理 panic(已兜住)");
                Ok(FALSE)
            }
        }
    }
}

impl ITfTextInputProcessor_Impl for TextService_Impl {
    fn Activate(&self, ptim: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        self.state.call(|state| {
            state.secure.set(false);
            state.activate(self, ptim, tid)
        })
    }

    fn Deactivate(&self) -> Result<()> {
        self.state.call(|state| {
            crate::keyfeed::remove();
            let secure = state.secure.replace(false);
            state.unadvise_layout();
            crate::ui_element::end(&state.shared, &state.client);
            crate::client::flush_commit_acks(&state.shared, &state.client);
            state.shared.ui_mgr.borrow_mut().take();
            state.poll.borrow_mut().take();
            state.shared.bump_context_epoch();
            state.shared.langbar_sink.borrow_mut().take();
            // 停用可能发生在切换输入法/关闭应用时;先把敲了一半的拼音落定。
            state.pending.borrow_mut().take();
            let last = state.shared.last_context.borrow().clone();
            if !secure
                && let Some(context) = last
                && let Some(reply) = state.request(Request::Focus {
                    session: state.shared.session,
                    focused: false,
                })
            {
                state.apply(&context, &reply, None);
            }
            state.shared.last_context.borrow_mut().take();
            edit::clear_composition(&state.shared);
            if let Some(key) = state.preserved.take()
                && let Some(thread_mgr) = state.thread_mgr.borrow().clone()
                && let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>()
            {
                let _ = unsafe { keystroke.UnpreserveKey(&GUID_PRESERVED_PUNCT, &key) };
            }
            crate::mode::unadvise(std::mem::take(&mut *state.mode_advice.borrow_mut()));
            if let Some(single) = state.function_source.borrow_mut().take() {
                let _ = unsafe {
                    single.UnadviseSingleSink(state.client_id.get(), &ITfFunctionProvider::IID)
                };
            }
            if let Some(button) = state.langbar.borrow_mut().take() {
                crate::langbar::remove(&button, state.thread_mgr.borrow().as_ref());
            }
            if let Some(source) = state.source.borrow().clone() {
                unsafe {
                    let _ = source.UnadviseSink(state.focus_cookie.get());
                }
            }
            *state.source.borrow_mut() = None;
            if let Some(thread_mgr) = state.thread_mgr.borrow().clone()
                && let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>()
            {
                unsafe {
                    let _ = keystroke.UnadviseKeyEventSink(state.client_id.get());
                }
            }
            *state.thread_mgr.borrow_mut() = None;
            *state.shared.thread_mgr.borrow_mut() = None;
            state.client_id.set(0);
            if let Some(mut client) = state.client.borrow_mut().take() {
                // 停用不在编辑锁内:把已入队的写回证明随 Goodbye 一起送出,
                // 避免连接关闭时把刚完成的提交证明丢掉。
                let _ = client.round_trip_with_acks(&Request::Goodbye {
                    session: state.shared.session,
                });
            }
            let (applied, rejected) = state.shared.ledger.borrow().counters();
            let (resolved, unresolved, resubmitted, dropped) =
                state.shared.uncertain.borrow().counters();
            log(&format!(
                "停用:提交账本 applied={applied} rejected={rejected} 待核 resolved={resolved} unresolved={unresolved} resubmitted={resubmitted} dropped={dropped}"
            ));
            log("停用");
            Ok(())
        })
    }
}

impl ITfTextInputProcessorEx_Impl for TextService_Impl {
    /// 安全桌面(登录/凭据 UI)以 Ex 接口激活;记下标记后全部按键直通。
    fn ActivateEx(&self, ptim: Ref<ITfThreadMgr>, tid: u32, dwflags: u32) -> Result<()> {
        self.state.call(|state| {
            state.secure.set(dwflags & TF_TMAE_SECUREMODE != 0);
            if state.secure.get() {
                log("安全桌面:输入法只直通按键");
            }
            state.activate(self, ptim, tid)
        })
    }
}

impl ITfTextEditSink_Impl for TextService_Impl {
    fn OnEndEdit(
        &self,
        pic: windows::core::Ref<ITfContext>,
        ec: u32,
        record: windows::core::Ref<ITfEditRecord>,
    ) -> Result<()> {
        self.state.call(|s| {
            let shared = &s.shared;
            // 范围属性可在同一文档内改变。通知自带只读 cookie，不能在这里再申请同步锁。
            if let Ok(ctx) = pic.ok()
                && let Some(a) = shared.anchor.get()
                && a.context == ctx.as_raw() as usize
                && crate::context_probe::current_privacy(ctx, ec) != ProbePrivacy::Normal
                && shared.anchor.get() == Some(a)
            {
                // Unknown 允许基础写回，不能让旧授权的在途写回继承新范围。
                shared.input_focus.set(None);
                shared.privacy.set(ProbePrivacy::Unknown);
                shared.cancel_range();
                return Ok(());
            }
            let tracked = shared.tracked.borrow_mut().take();
            if let Ok(ctx) = pic.ok()
                && let Some(a) = shared.anchor.get()
                && a.context == ctx.as_raw() as usize
                && shared.privacy.get() == ProbePrivacy::Normal
                && !shared.composing()
                && let Some((range, p, total)) = tracked
            {
                let extent = crate::ranges::extent(&range);
                let end = crate::edit::doc_end(ctx, ec);
                let caret = crate::edit::caret_acp(ctx, ec);
                let changed = (|| {
                    use windows::Win32::UI::TextServices::TF_GTP_INCL_TEXT;
                    let updates = unsafe {
                        record
                            .ok()
                            .ok()?
                            .GetTextAndPropertyUpdates(TF_GTP_INCL_TEXT, &[])
                            .ok()?
                    };
                    let mut ranges = [None, None];
                    let mut fetched = 0;
                    unsafe { updates.Next(&mut ranges, &mut fetched).ok()? };
                    if fetched != 1 {
                        return None;
                    }
                    crate::ranges::extent(ranges[0].as_ref()?)
                })();
                if shared.anchor.get() != Some(a) {
                    return Ok(());
                }
                if changed == Some((p.start, 0))
                    && extent == changed
                    && caret == Some(p.start)
                    && end == total.checked_sub(p.utf16_len)
                    && end.is_some()
                {
                    shared
                        .receipts
                        .borrow_mut()
                        .push_back(lueying_protocol::v1::Operation::Undo(p));
                    shared.anchor.set(None);
                } else if extent == Some((p.start, p.utf16_len))
                    && end == Some(total)
                    && caret == Some(p.end)
                {
                    shared.tracked.replace(Some((range, p, total)));
                } else {
                    shared.anchor.set(None);
                    shared
                        .receipts
                        .borrow_mut()
                        .push_back(lueying_protocol::v1::Operation::CancelWrite);
                }
            }
            Ok(())
        })
    }
}
impl ITfThreadFocusSink_Impl for TextService_Impl {
    /// 线程焦点:切窗口时 ITfKeyEventSink::OnSetFocus 不触发,走这条。
    /// 失焦侧清组合(由 Server 落定),避免拼音串跟随到下一个窗口。
    fn OnSetThreadFocus(&self) -> Result<()> {
        self.state.call(|state| {
            let _ = catch_unwind(AssertUnwindSafe(|| state.focus_changed(self, true)));
            Ok(())
        })
    }

    fn OnKillThreadFocus(&self) -> Result<()> {
        self.state.call(|state| {
            let _ = catch_unwind(AssertUnwindSafe(|| state.focus_changed(self, false)));
            Ok(())
        })
    }
}
