//! 编辑会话与组句写操作。TSF 不允许直接改文档,必须经 RequestEditSession;
//! 只用异步会话(不带 TF_ES_SYNC):沉浸式应用的文本存区跨进程,同步会话会崩宿主。
//! 会话末尾量组句/光标屏幕矩形报给 Server(候选窗定位)。
//! 只经 IMM32 `CANDIDATEFORM` 报位置的宿主(Java AWT/Swing 一类 CUAS 应用),
//! 由本模块补发 `IMN_OPENCANDIDATE` 并采信那个落点。

use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::OnceLock;

use lueying_protocol::{CommitBatchMeta, CommitPart, Request};
use windows::Win32::Foundation::{E_FAIL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, MONITOR_DEFAULTTONULL, MonitorFromPoint};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, GetProcessDpiAwareness,
    LogicalToPhysicalPointForPerMonitorDPI, PROCESS_PER_MONITOR_DPI_AWARE,
};
use windows::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_EXCLUDE, CFS_POINT, IMN_CLOSECANDIDATE, IMN_OPENCANDIDATE,
    ImmGetCandidateWindow, ImmGetContext, ImmReleaseContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::TextServices::{
    INSERT_TEXT_AT_SELECTION_FLAGS, ITfComposition, ITfCompositionSink, ITfCompositionSink_Impl,
    ITfContext, ITfContextComposition, ITfContextView, ITfEditSession, ITfEditSession_Impl,
    ITfInsertAtSelection, ITfRange, TF_AE_END, TF_ANCHOR_END, TF_ANCHOR_START,
    TF_DEFAULT_SELECTION, TF_E_DISCONNECTED, TF_ES_READ, TF_ES_READWRITE, TF_IAS_QUERYONLY,
    TF_SELECTION, TF_SELECTIONSTYLE, TF_SS_TRANSITORY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUITHREADINFO, GetAncestor, GetClientRect, GetForegroundWindow, GetGUIThreadInfo,
    PostMessageW, WM_IME_NOTIFY,
};
use windows::core::{BOOL, Error, Interface, Ref, Result, implement};

pub(crate) mod caret;

use crate::apartment::ApartmentState;
use crate::attr;
use crate::client::Client;
use crate::log;
use crate::service::Shared;
use crate::writeback::{
    AnchorVerdict, Claim, EditCapture, EditLive, PartOrder, WriteAnchor, WriteExecution,
    validate_anchor, verify_edit,
};
use caret::anchor::Cause;

type SharedClient = Rc<RefCell<Option<Client>>>;

/// 一次写回的内容。按键路径带 commit;停顿轮询只换 preedit。
pub(crate) struct Write {
    pub(crate) commit: Option<String>,
    /// 与 `commit` 拼出的文本逐段对应的提交身份;没有证明时为空。
    pub(crate) parts: Vec<CommitPart>,
    /// 本批出站提交的批次身份;服务端没有分配时为空。
    pub(crate) batch: Option<CommitBatchMeta>,
    pub(crate) preedit: String,
    /// 触发这次写回的虚拟键;E2E 用它在完成日志里对号。轮询/失焦为 `None`。
    pub(crate) key: Option<u32>,
    /// 轮询写回发出时的状态;按键路径为 `None`。
    pub(crate) guard: Option<Guard>,
    /// 失焦落定:允许写回已经切走的旧输入框,只上屏、不再碰新输入框的组句。
    pub(crate) allow_stale: bool,
    /// 提交账本 token。只有登记为可写时才有,编辑会话据此保证恰一次写入。
    pub(crate) token: Option<u64>,
    /// 写前计划已经把这批提交处理完(判旧/在途/已写回):不得再补证明。
    pub(crate) ack_settled: bool,
}

/// 停顿轮询写回的过期条件:发出后输入没变,文档里仍是那份内联文本。
pub(crate) struct Guard {
    pub(crate) revision: u64,
    pub(crate) base_preedit: String,
}

/// 一次文档更新:先上屏 commit,再放 preedit(空 = 收组句)。
#[implement(ITfEditSession, Agile = false)]
struct UpdateSession {
    state: ApartmentState<UpdateSessionState>,
}

struct UpdateSessionState {
    context: ITfContext,
    session: u64,
    shared: Rc<Shared>,
    client: SharedClient,
    write: Write,
    /// 编辑发起时捕获的文档/组句/修订/片段顺序。
    capture: EditCapture,
    anchor: Option<crate::ranges::Anchor>,
}

// 异步写回尚未建立组句或送出 Applied 时，新探测不能替换它的锚点。
impl Drop for UpdateSessionState {
    fn drop(&mut self) {
        if self.capture.context_epoch == self.shared.context_epoch.get() {
            self.shared
                .pending_writes
                .set(self.shared.pending_writes.get() - 1);
        }
    }
}

impl ITfEditSession_Impl for UpdateSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        self.state.call(|state| {
            // 编辑会话只在内存里记录写回结果;CommitAck 必须离开编辑锁后由
            // 轮询/下一请求统一发送,禁止在这里同步往返 Server。
            let execution = Cell::new(None::<WriteExecution>);
            // 编辑发起时捕获的文档/组句/修订/片段顺序先重验:锚点、范围、
            // 完整拼接与顺序任何一项对不上都不写。只有确定零写才允许同批重试。
            // 在任何组句正文重验之前挡住跨焦点和已变私密的异步写回。
            if state.capture.context_epoch != state.shared.context_epoch.get() {
                if let Some(token) = state.write.token {
                    state
                        .shared
                        .ledger
                        .borrow_mut()
                        .reject(token, WriteExecution::Stale);
                }
                return Ok(());
            }
            if !crate::context_probe::write_allowed(
                &state.context,
                &state.shared,
                &state.client,
                ec,
                state.capture.context_epoch,
            ) {
                settle_ack(&state.shared, &state.write, Some(WriteExecution::Stale));
                return Ok(());
            }
            let live = live_edit_facts(
                &state.shared,
                &state.context,
                ec,
                &state.capture,
                crate::context_probe::can_read(&state.shared, &state.client),
            );
            let verdict = verify_edit(
                &state.capture,
                &live,
                &state.write.parts,
                state.write.commit.as_deref(),
            );
            if verdict.rejected() {
                log(&format!(
                    "编辑会话重验拒绝 reason={} commit段={} preedit字={}",
                    verdict.reason,
                    crate::logfmt::commit_parts(state.write.commit.as_deref()),
                    crate::logfmt::preedit_chars(&state.write.preedit)
                ));
                if let Some(execution) = verdict.execution {
                    if state.write.token.is_some() {
                        reject_token(&state.shared, state.write.token, execution);
                    } else {
                        settle_ack(&state.shared, &state.write, Some(execution));
                    }
                }
                return Ok(());
            }
            let preedit_text = if verdict.write_preedit {
                state.write.preedit.clone()
            } else {
                String::new()
            };
            if state.write.commit.is_none() && !verdict.write_preedit {
                // 只落在内联文本,但重验判定不应再写:确定零写,直接收尾。
                settle_ack(&state.shared, &state.write, Some(WriteExecution::Stale));
                return Ok(());
            }
            // 写前门:同批次已写过/已判旧/已回收的 token 绝不再写第二遍。
            // 这一裁决在编辑会话内做,TSF 串行化保证两个会话不会同时通过。
            if let Some(token) = state.write.token {
                match state.shared.ledger.borrow().claim(token) {
                    Claim::Ready => {}
                    Claim::AlreadyApplied => {
                        log(&format!(
                            "提交账本跳过重复写回 reason=already-applied 段数={}",
                            crate::writeback::assigned_count(&state.write.parts)
                        ));
                        return Ok(());
                    }
                    Claim::Rejected => {
                        log("提交账本跳过旧批次写回 reason=rejected");
                        return Ok(());
                    }
                    Claim::Unknown => {
                        log("提交账本 token 已回收,保守跳过写回");
                        return Ok(());
                    }
                }
                // 权威锚点校验:会话实例代、焦点代、文档锚点、写入范围、批次号。
                let verdict = anchor_verdict(&state.shared, &state.write, &state.context);
                match verdict {
                    AnchorVerdict::Ready => {}
                    AnchorVerdict::Stale(reason) => {
                        log(&format!("写回前锚点已失效 reason={reason}"));
                        reject_token(&state.shared, state.write.token, WriteExecution::Stale);
                        return Ok(());
                    }
                    AnchorVerdict::RangeMismatch => {
                        // 范围对不上:正文可以照常上屏,但绝不学习。
                        if state.shared.anchor.get().is_some() {
                            reject_token(&state.shared, state.write.token, WriteExecution::Stale);
                            state.shared.cancel_range();
                            return Ok(());
                        }
                        log("写回范围与片段不一致:只上屏不学习");
                        reject_token(&state.shared, state.write.token, WriteExecution::Ambiguous);
                    }
                }
            }
            // 同一线程里换输入框后,两个上下文的编辑会话执行顺序没有保证;
            // 旧输入框的写回不能落到新输入框的组句/光标状态上。
            let current = is_write_context(&state.shared, &state.context);
            if !current && !state.write.allow_stale {
                // 只记片数与字数:上屏词、内联拼音与旧输入框正文都不进日志。
                log(&format!(
                    "编辑会话跳过:上下文已切换 commit段={} preedit字={}",
                    crate::logfmt::commit_parts(state.write.commit.as_deref()),
                    crate::logfmt::preedit_chars(&state.write.preedit)
                ));
                execution.set(Some(WriteExecution::Stale));
                settle_ack(&state.shared, &state.write, execution.get());
                return Ok(());
            }
            if !current {
                // 失焦落定:只把已经取到的上屏文本写回旧输入框。新输入框可能
                // 已经起了组句,不能碰共享组句状态,也不写内联拼音。
                if let Some(text) = &state.write.commit {
                    let result =
                        commit_text(&state.shared, &state.context, ec, text, true, &mut None);
                    execution.set(Some(commit_execution(&result)));
                    if let Err(error) = &result {
                        log(&format!("失焦落定失败: {error}"));
                    }
                }
                settle_ack(&state.shared, &state.write, execution.get());
                return Ok(());
            }
            if let Some(guard) = &state.write.guard
                && (state.shared.revision.get() != guard.revision
                    || state.shared.preedit.borrow().as_str() != guard.base_preedit.as_str())
            {
                if state.shared.anchor.get().is_some() && state.write.commit.is_some() {
                    reject_token(&state.shared, state.write.token, WriteExecution::Stale);
                    state.shared.cancel_range();
                    return Ok(());
                }
                // 过期的是内联文本,不是已经取走的上屏文本。丢弃 commit 会把
                // 快速点选/别的窗口切模式产生的字吞掉;编辑会话按请求顺序执行,
                // 先落的旧 commit 不会覆盖随后按键自己的写回。
                if let Some(text) = &state.write.commit {
                    let result =
                        commit_text(&state.shared, &state.context, ec, text, false, &mut None);
                    execution.set(Some(commit_execution(&result)));
                    if let Err(error) = &result {
                        log(&format!("过期轮询上屏失败: {error}"));
                    }
                }
                settle_ack(&state.shared, &state.write, execution.get());
                return Ok(());
            }
            let mut written = None;
            let before = state.anchor;
            if state.write.commit.is_some() && before != state.shared.anchor.get() {
                reject_token(&state.shared, state.write.token, WriteExecution::Stale);
                state.shared.cancel_range();
                return Ok(());
            }
            let result = catch_unwind(AssertUnwindSafe(|| {
                if let Some(text) = &state.write.commit {
                    if let Some(a) = before {
                        let start = match live_composition(&state.shared, &state.context) {
                            Some(c) => unsafe { c.GetRange().ok() }
                                .and_then(|r| crate::ranges::extent(&r))
                                .map(|e| e.0),
                            None => caret_acp(&state.context, ec),
                        };
                        if a.context != state.context.as_raw() as usize
                            || start != Some(a.position)
                            || state.shared.privacy.get() != crate::privacy::ProbePrivacy::Normal
                        {
                            state.shared.cancel_range();
                            execution.set(Some(WriteExecution::Stale));
                            return Err(Error::from(E_FAIL));
                        }
                    }
                    match commit_text(&state.shared, &state.context, ec, text, false, &mut written)
                    {
                        Ok(TextCommit::Applied) => {
                            // 正文已写入;后续 preedit 失败也不得回头改判。
                            execution.set(Some(WriteExecution::Complete));
                        }
                        Ok(TextCommit::EndCompositionFailed) => {
                            execution.set(Some(WriteExecution::EndCompositionFailed));
                            return Err(Error::from(E_FAIL));
                        }
                        Err(error) => {
                            execution.set(Some(WriteExecution::Failed));
                            return Err(error);
                        }
                    }
                }
                // commit 会结束并清空旧组句;之后即使 preedit 字符串相同,
                // 也是一份全新的组合,必须算 Edit 而不是布局同步。
                let preedit_changed = !preedit_text.is_empty()
                    && shared_preedit_differs(&state.shared, &preedit_text);
                let skip_preedit = !verdict.write_preedit && state.write.commit.is_some();
                let preedit_result = if skip_preedit {
                    Ok(())
                } else if preedit_text.is_empty() {
                    end_composition(&state.shared, ec)
                } else {
                    update_preedit(
                        &state.shared,
                        &state.client,
                        state.session,
                        &state.context,
                        ec,
                        &preedit_text,
                    )
                };
                if let Err(error) = preedit_result {
                    // 正文已经写过:这里只影响内联文本,不能把 commit 标失败。
                    execution.set(Some(if state.write.commit.is_some() {
                        WriteExecution::BodyAppliedPreeditFailed
                    } else {
                        WriteExecution::Failed
                    }));
                    return Err(error);
                }
                execution.set(Some(WriteExecution::Complete));
                let cause = if preedit_changed {
                    Cause::Edit
                } else {
                    Cause::Layout
                };
                caret::report_caret(
                    &state.shared,
                    &state.client,
                    state.session,
                    &state.context,
                    ec,
                    cause,
                );
                let key = state
                    .write
                    .key
                    .map_or_else(String::new, |vk| format!(" vk={vk}"));
                log(&format!(
                    "编辑会话完成{key} commit段={} 确认段={} preedit字={}",
                    crate::logfmt::commit_parts(state.write.commit.as_deref()),
                    crate::writeback::assigned_count(&state.write.parts),
                    crate::logfmt::preedit_chars(&preedit_text)
                ));
                Ok(())
            }));
            let done = match result {
                Ok(result) => {
                    // 提交前 panic 无法判断是否写了正文,按模糊处理。
                    if execution.get().is_none() {
                        execution.set(Some(WriteExecution::Ambiguous));
                    }
                    result
                }
                Err(_) => {
                    if execution.get().is_none() {
                        execution.set(Some(WriteExecution::Ambiguous));
                    }
                    log("编辑会话回调 panic(已兜住)");
                    Err(Error::from(E_FAIL))
                }
            };
            if let Some(a) = before
                && state.write.commit.is_some()
                && state.shared.anchor.get() == before
            {
                let proof = (|| {
                    if done.is_err()
                        || !matches!(execution.get(), Some(WriteExecution::Complete))
                        || state.write.token.is_none()
                        || state.shared.privacy.get() != crate::privacy::ProbePrivacy::Normal
                        || !crate::context_probe::write_allowed(
                            &state.context,
                            &state.shared,
                            &state.client,
                            ec,
                            state.capture.context_epoch,
                        )
                        || !is_write_context(&state.shared, &state.context)
                    {
                        return None;
                    }
                    let range = written.as_ref()?;
                    let extent = crate::ranges::extent(range)?;
                    if extent.1 > 4096
                        || extent.0 != a.position
                        || extent.1 != state.capture.commit_utf16
                    {
                        return None;
                    }
                    if preedit_text.is_empty()
                        && caret_acp(&state.context, ec) != Some(extent.0.checked_add(extent.1)?)
                    {
                        return None;
                    }
                    let mut actual = vec![0; extent.1 as usize + 1];
                    let mut n = 0;
                    unsafe { range.GetText(ec, 0, &mut actual, &mut n).ok()? };
                    if n != extent.1 || state.shared.anchor.get() != before {
                        return None;
                    }
                    actual.truncate(n as usize);
                    a.applied(state.write.batch?, &state.write.parts, extent, &actual)
                })();
                if let Some(lueying_protocol::v1::Operation::Applied { meta, parts }) = proof {
                    let p = parts.last().unwrap();
                    state.shared.anchor.set(Some(crate::ranges::Anchor {
                        position: p.end,
                        revision: p.revision,
                        ..a
                    }));
                    if parts.len() == 1
                        && preedit_text.is_empty()
                        && let Some(total) = doc_end(&state.context, ec)
                    {
                        state
                            .shared
                            .tracked
                            .replace(Some((written.unwrap(), p.clone(), total)));
                    }
                    state
                        .shared
                        .receipts
                        .borrow_mut()
                        .push_back(lueying_protocol::v1::Operation::Applied { meta, parts });
                } else {
                    state.shared.cancel_range();
                }
            }
            settle_ack(&state.shared, &state.write, execution.get());
            done
        })
    }
}

/// 一次上屏正文的物理结果。`EndComposition` 失败时正文可能已经写入。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TextCommit {
    Applied,
    EndCompositionFailed,
}

fn commit_execution(result: &Result<TextCommit>) -> WriteExecution {
    match result {
        Ok(TextCommit::Applied) => WriteExecution::Complete,
        Ok(TextCommit::EndCompositionFailed) => WriteExecution::EndCompositionFailed,
        Err(_) => WriteExecution::Failed,
    }
}

/// 写回前锚点事实:与纯校验器共用同一份输入,避免生产/测试两套判断。
fn anchor_verdict(shared: &Shared, write: &Write, context: &ITfContext) -> AnchorVerdict {
    let Some(meta) = write.batch else {
        return AnchorVerdict::Ready;
    };
    let commit = write.commit.as_deref().unwrap_or("");
    let expected_utf16 = write
        .parts
        .iter()
        .map(|part| part.utf16_len)
        .fold(0u32, |acc, len| acc.saturating_add(len));
    let anchor = WriteAnchor {
        session: shared.session,
        batch_session: meta.session,
        incarnation: shared.wire_incarnation.get(),
        batch_incarnation: meta.incarnation,
        known_incarnation: shared.wire_incarnation.get(),
        focus_epoch: shared.wire_focus_epoch.get(),
        batch_focus_epoch: meta.focus_epoch,
        context: context.as_raw() as usize,
        live_context: shared
            .last_context
            .borrow()
            .as_ref()
            .map(|current| current.as_raw() as usize),
        allow_stale_context: write.allow_stale,
        expected_utf16,
        actual_utf16: commit.encode_utf16().count().try_into().unwrap_or(u32::MAX),
    };
    validate_anchor(&anchor)
}

/// 编辑发起时捕获:目标文档、组句身份/内联文本、本地修订与片段顺序。
/// 只读共享状态,不申请编辑锁,不触发任何 I/O。
fn capture_write(shared: &Shared, write: &Write, context: &ITfContext) -> EditCapture {
    let composition = shared
        .composition
        .borrow()
        .as_ref()
        .map(|composition| composition.as_raw() as usize);
    let composition_context = shared
        .composition_context
        .borrow()
        .as_ref()
        .map(|context| context.as_raw() as usize);
    EditCapture {
        document: context.as_raw() as usize,
        context_epoch: shared.context_epoch.get(),
        revision: shared.revision.get(),
        composition,
        composition_context,
        preedit: shared.preedit.borrow().clone(),
        commit_utf16: write
            .commit
            .as_deref()
            .and_then(|text| u32::try_from(text.encode_utf16().count()).ok())
            .unwrap_or(0),
        parts: PartOrder::capture(&write.parts),
        allow_stale: write.allow_stale,
    }
}

/// 会话内重新观察现场。组句正文只读捕获时的长度,不多读宿主文本。
fn live_edit_facts(
    shared: &Shared,
    context: &ITfContext,
    ec: u32,
    capture: &EditCapture,
    read_composition: bool,
) -> EditLive {
    let composition = shared
        .composition
        .borrow()
        .as_ref()
        .map(|composition| composition.as_raw() as usize);
    let composition_context = shared
        .composition_context
        .borrow()
        .as_ref()
        .map(|context| context.as_raw() as usize);
    let composition_text_ok =
        if read_composition && capture.composition.is_some() && composition.is_some() {
            composition_text_matches(shared, ec, &capture.preedit)
        } else {
            None
        };
    let selection_empty = if capture.composition.is_none() {
        selection_empty(context, ec)
    } else {
        None
    };
    EditLive {
        document: context.as_raw() as usize,
        context_epoch: shared.context_epoch.get(),
        revision: shared.revision.get(),
        composition,
        composition_context,
        without_read: !read_composition,
        composition_text_ok,
        selection_empty,
        document_is_current: is_write_context(shared, context),
    }
}

/// 组句范围文本是否仍等于捕获时的内联文本。读取失败返回 `None`。
fn composition_text_matches(shared: &Shared, ec: u32, expected: &str) -> Option<bool> {
    let composition = shared.composition.borrow().clone()?;
    let range = unsafe { composition.GetRange().ok()? };
    let capacity = expected.encode_utf16().count().max(1);
    let mut buf = vec![0u16; capacity];
    let mut count = 0u32;
    unsafe { range.GetText(ec, 0, &mut buf, &mut count).ok()? };
    let count = (count as usize).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..count]);
    Some(text == expected)
}

/// 插入路径下选区是否仍为空(折叠光标)。读取失败返回 `None`(不写)。
pub(crate) fn doc_end(context: &ITfContext, ec: u32) -> Option<u32> {
    let end = unsafe { context.GetEnd(ec).ok()? };
    crate::ranges::extent(&end).map(|e| e.0)
}
pub(crate) fn caret_acp(context: &ITfContext, ec: u32) -> Option<u32> {
    let mut selection = [TF_SELECTION::default()];
    let mut fetched = 0;
    unsafe {
        context
            .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
            .ok()?
    };
    if fetched != 1 {
        return None;
    }
    let range = unsafe { ManuallyDrop::take(&mut selection[0].range) }?;
    let (start, len) = crate::ranges::extent(&range)?;
    (len == 0).then_some(start)
}
fn selection_empty(context: &ITfContext, ec: u32) -> Option<bool> {
    let mut selection = [TF_SELECTION::default()];
    let mut fetched = 0u32;
    unsafe {
        context
            .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
            .ok()?;
    }
    if fetched == 0 {
        return None;
    }
    let range = unsafe { ManuallyDrop::take(&mut selection[0].range) }?;
    unsafe { range.IsEmpty(ec) }
        .ok()
        .map(|empty| empty.as_bool())
}

/// 把 token 判旧并回旧证明。返回是否真的排入了证明。
fn reject_token(shared: &Shared, token: Option<u64>, execution: WriteExecution) -> bool {
    let Some(token) = token else {
        return false;
    };
    let ack = shared.ledger.borrow_mut().reject(token, execution);
    shared.queue_ack(ack)
}

/// 把编辑会话的结果收进账本;只有编辑会话真正完成写回后才会晋升 `Applied`。
/// 真正的 ACK 在离开编辑锁后由有界异步队列发送。
fn settle_ack(shared: &Shared, write: &Write, execution: Option<WriteExecution>) {
    let Some(execution) = execution else {
        return;
    };
    if write.ack_settled {
        return;
    }
    // 未写正文时绝不发出 Applied 证明:只有内联文本变化的那次执行没有提交片段。
    if write.commit.is_none() && execution.text_written() && !write.parts.is_empty() {
        log("拒绝未写先确认:执行没有提交正文却带片段");
        return;
    }
    if let Some(token) = write.token {
        let ack = shared.ledger.borrow_mut().complete(token, execution);
        let _ = shared.queue_ack(ack);
        return;
    }
    // 没有账本 token 的旧路径(v3/v4 无批次身份):保留逐段映射,防止丢证明。
    if write.batch.is_some() {
        let _ = shared.queue_ack(crate::writeback::ack_batch(
            write.batch,
            &write.parts,
            execution,
        ));
    }
}

/// 请求异步读写会话;写入结果在回调里记日志。
pub(crate) fn request_update(
    context: &ITfContext,
    client_id: u32,
    session: u64,
    shared: Rc<Shared>,
    client: SharedClient,
    write: Write,
) -> Result<()> {
    // 请求本身失败时还没有执行任何物理写入;凭证交给账本记成可重试/已取消,
    // 绝不记成 `Applied`。证明离开编辑锁后由有界异步队列发送。
    let failure_parts = write.parts.clone();
    let failure_batch = write.batch;
    let failure_token = write.token;
    let failure_settled = write.ack_settled;
    // 发起时捕获:目标文档、组句身份/内联文本、本地修订、片段顺序。
    let capture = capture_write(&shared, &write, context);
    shared.pending_writes.set(shared.pending_writes.get() + 1);
    let edit: ITfEditSession = UpdateSession {
        state: ApartmentState::new(UpdateSessionState {
            context: context.clone(),
            session,
            shared: Rc::clone(&shared),
            client,
            write,
            capture,
            anchor: shared.anchor.get(),
        }),
    }
    .into();
    match unsafe { context.RequestEditSession(client_id, &edit, TF_ES_READWRITE) } {
        Ok(hr) => match hr.ok() {
            Ok(()) => Ok(()),
            Err(error) => {
                record_request_failure(
                    &shared,
                    failure_token,
                    failure_settled,
                    &failure_parts,
                    failure_batch,
                    &error,
                );
                Err(error)
            }
        },
        Err(error) => {
            record_request_failure(
                &shared,
                failure_token,
                failure_settled,
                &failure_parts,
                failure_batch,
                &error,
            );
            Err(error)
        }
    }
}

fn record_request_failure(
    shared: &Shared,
    token: Option<u64>,
    settled: bool,
    parts: &[CommitPart],
    batch: Option<CommitBatchMeta>,
    error: &Error,
) {
    if settled {
        return;
    }
    let execution = if error.code() == TF_E_DISCONNECTED {
        WriteExecution::Cancelled
    } else {
        WriteExecution::Failed
    };
    if let Some(token) = token {
        let ack = shared.ledger.borrow_mut().complete(token, execution);
        let _ = shared.queue_ack(ack);
        return;
    }
    if let Some(batch) = crate::writeback::ack_batch(batch, parts, execution) {
        let _ = shared.queue_ack(Some(batch));
    }
}

/// 有组句就把组句范围替换成文本再收组句,否则在选区插入。
/// `stale` 为失焦落定:只认属于这个上下文的组句,绝不清理新输入框的状态。
fn commit_text(
    shared: &Shared,
    context: &ITfContext,
    ec: u32,
    text: &str,
    stale: bool,
    written: &mut Option<ITfRange>,
) -> Result<TextCommit> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let composition = if stale {
        composition_for(shared, context)
    } else {
        live_composition(shared, context)
    };
    match composition {
        Some(composition) => {
            let range = unsafe { composition.GetRange()? };
            unsafe { range.SetText(ec, 0, &utf16)? };
            // 移动选区失败也要结束组句,否则旧输入框里会留下无法再管的拼音。
            if let Err(error) = move_selection_to_end(context, ec, &range) {
                log(&format!("上屏后移动光标失败: {error}"));
            }
            let ended = unsafe { composition.EndComposition(ec) };
            // 组句已经结束;部分上屏时随后的 update_preedit 要新起一个组句,
            // 不能复用这个已结束的对象。
            clear_composition(shared);
            if let Err(error) = ended {
                // SetText 已经成功:正文已写入,不能因为收组句失败改判成
                // 「没写」。细分状态交给写回证明,稍后重验。
                log(&format!("上屏后结束组句失败: {error}"));
                return Ok(TextCommit::EndCompositionFailed);
            }
            // 让宿主按上屏后的光标刷新 CANDIDATEFORM,下一次组合才有新位置。
            // 失焦落定时焦点可能已在别处,不能再往新窗口补发候选通知。
            if !stale {
                post_imm_candidate(true);
            }
            *written = Some(range);
        }
        None => {
            let insert: ITfInsertAtSelection = context.cast()?;
            // 标志不能用 NOQUERY:它不回传 range,windows-rs 会把 NULL 当失败。
            let range = unsafe {
                insert.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &utf16)?
            };
            // 不移光标的话下一次插入又落在原处,字会从右往左堆。
            move_selection_to_end(context, ec, &range)?;
            *written = Some(range);
        }
    }
    Ok(TextCommit::Applied)
}

fn shared_preedit_differs(shared: &Shared, preedit: &str) -> bool {
    shared.preedit.borrow().as_str() != preedit
}

/// 只有最近一次按键所在的输入框能接收异步写回。
fn is_write_context(shared: &Shared, context: &ITfContext) -> bool {
    shared
        .last_context
        .borrow()
        .as_ref()
        .is_some_and(|current| current.as_raw() == context.as_raw())
}

/// 只取属于这个上下文的组句;上下文不一致时返回 `None` 且不改共享状态。
fn composition_for(shared: &Shared, context: &ITfContext) -> Option<ITfComposition> {
    let owned = shared
        .composition_context
        .borrow()
        .as_ref()
        .is_some_and(|owner| owner.as_raw() == context.as_raw());
    if !owned {
        return None;
    }
    shared.composition.borrow().clone()
}

/// 当前上下文自己的组句。上下文不一致时丢弃旧对象,避免异步会话在新输入框里
/// 复用旧输入框的组句(两个上下文的编辑会话队列互不影响,执行顺序无法保证)。
fn live_composition(shared: &Shared, context: &ITfContext) -> Option<ITfComposition> {
    let same = shared
        .composition_context
        .borrow()
        .as_ref()
        .is_some_and(|owner| owner.as_raw() == context.as_raw());
    if same {
        return shared.composition.borrow().clone();
    }
    if shared.composition.borrow().is_some() {
        clear_composition(shared);
    }
    None
}

pub(crate) fn clear_composition(shared: &Shared) {
    shared.composition.borrow_mut().take();
    shared.composition_context.borrow_mut().take();
    shared.preedit.borrow_mut().clear();
    shared.caret_pending.set(None);
    shared
        .caret_generation
        .set(shared.caret_generation.get().wrapping_add(1));
    shared.caret_anchor.borrow_mut().reset();
    shared.caret_delivered.set(None);
    shared.context_transitory.set(false);
}

fn update_preedit(
    shared: &Rc<Shared>,
    client: &SharedClient,
    session: u64,
    context: &ITfContext,
    ec: u32,
    preedit: &str,
) -> Result<()> {
    let composition = match live_composition(shared, context) {
        Some(composition) => composition,
        None => start_composition(shared, client, session, context, ec)?,
    };
    let utf16: Vec<u16> = preedit.encode_utf16().collect();
    let range = unsafe { composition.GetRange()? };
    unsafe { range.SetText(ec, 0, &utf16)? };
    *shared.preedit.borrow_mut() = preedit.to_string();
    attr::mark(context, ec, &range);
    move_selection_to_end(context, ec, &range)
}

/// 在当前选区起一个空组句;组句 sink 交给框架持有。
fn start_composition(
    shared: &Rc<Shared>,
    client: &SharedClient,
    session: u64,
    context: &ITfContext,
    ec: u32,
) -> Result<ITfComposition> {
    let insert: ITfInsertAtSelection = context.cast()?;
    let range = unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[])? };
    let context_composition: ITfContextComposition = context.cast()?;
    let sink: ITfCompositionSink = CompositionSink {
        state: ApartmentState::new(CompositionSinkState {
            shared: shared.clone(),
            client: Rc::clone(client),
            session,
            context: context.clone(),
        }),
    }
    .into();
    let composition = unsafe { context_composition.StartComposition(ec, &range, &sink)? };
    shared.caret_pending.set(None);
    shared
        .caret_generation
        .set(shared.caret_generation.get().wrapping_add(1));
    shared.caret_anchor.borrow_mut().reset();
    shared.caret_delivered.set(None);
    let transitory = unsafe { context.GetStatus() }
        .map(|status| status.dwStaticFlags & TF_SS_TRANSITORY != 0)
        .unwrap_or(false);
    shared.context_transitory.set(transitory);
    *shared.composition.borrow_mut() = Some(composition.clone());
    *shared.composition_context.borrow_mut() = Some(context.clone());
    // 已确认只经 IMM32 报位置的宿主,每次组合开始都要请它刷新候选窗落点。
    post_imm_candidate(false);
    Ok(composition)
}

/// 清空组句文本再结束,避免残留拼音。
fn end_composition(shared: &Shared, ec: u32) -> Result<()> {
    // 先取出所有权再借 mut,否则 `if let` 会把 `Ref` 拖到整个分支末尾。
    let composition = shared.composition.borrow().clone();
    if let Some(composition) = composition {
        // 清文本失败也要结束组句,否则文档里会留下无法再管的拼音。
        if let Ok(range) = unsafe { composition.GetRange() } {
            let _ = unsafe { range.SetText(ec, 0, &[]) };
        }
        let ended = unsafe { composition.EndComposition(ec) };
        // 收组句后补发一次 OPEN+CLOSE:Java AWT 收到 OPEN 才按当前光标
        // 重写 CANDIDATEFORM,CLOSE 让消息流与系统输入法成对。
        // 组句没真正结束时不通知宿主,免得它顺手关掉别的候选框。
        if ended.is_ok() {
            post_imm_candidate(true);
        }
    }
    clear_composition(shared);
    Ok(())
}

/// 宿主滚动/改布局后重新量一次组句矩形。只读会话,不改文档。
#[implement(ITfEditSession, Agile = false)]
struct CaretSession {
    state: ApartmentState<CaretSessionState>,
}

struct CaretSessionState {
    context: ITfContext,
    session: u64,
    generation: u64,
    shared: Rc<Shared>,
    client: SharedClient,
}

impl ITfEditSession_Impl for CaretSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        self.state.call(|state| {
            let owned = state
                .shared
                .composition_context
                .borrow()
                .as_ref()
                .is_some_and(|owner| owner.as_raw() == state.context.as_raw());
            if !owned || state.generation != state.shared.caret_generation.get() {
                return Ok(());
            }
            if state.shared.caret_pending.get() == Some(state.generation) {
                state.shared.caret_pending.set(None);
            }
            caret::report_caret(
                &state.shared,
                &state.client,
                state.session,
                &state.context,
                ec,
                Cause::Layout,
            );
            Ok(())
        })
    }
}

/// 宿主布局变化时由 `ITfTextLayoutSink` 调用;候选窗跟着滚动后的光标走。
pub(crate) fn refresh_caret(
    context: &ITfContext,
    client_id: u32,
    session: u64,
    shared: Rc<Shared>,
    client: SharedClient,
) {
    // reflow 会连续触发多次;同一时间只排一个只读会话。会话带着组合/
    // 焦点代次,晚到的旧回调不能清掉新组合排的新会话。
    if shared.caret_pending.get().is_some() {
        return;
    }
    let generation = shared.caret_generation.get();
    shared.caret_pending.set(Some(generation));
    let edit: ITfEditSession = CaretSession {
        state: ApartmentState::new(CaretSessionState {
            context: context.clone(),
            session,
            generation,
            shared: shared.clone(),
            client,
        }),
    }
    .into();
    let queued =
        unsafe { context.RequestEditSession(client_id, &edit, TF_ES_READ) }.and_then(|hr| hr.ok());
    if let Err(error) = queued {
        if shared.caret_pending.get() == Some(generation) {
            shared.caret_pending.set(None);
        }
        log(&format!("布局变化重报光标失败: {error}"));
    }
}

thread_local! {
    /// 本线程已确认是「TSF 三次查询给同一个退化矩形、只经 IMM32 报位置」的宿主。
    /// 典型是 CUAS 下的 Java AWT/Swing。
    static IMM_CANDIDATE_HOST: Cell<bool> = const { Cell::new(false) };
    /// 本线程的原生插入符不可信(Java 恒在客户区原点)。只置不清。
    static GUI_CARET_UNRELIABLE: Cell<bool> = const { Cell::new(false) };
}

fn imm_candidate_host() -> bool {
    IMM_CANDIDATE_HOST.with(Cell::get)
}

fn gui_caret_unreliable() -> bool {
    GUI_CARET_UNRELIABLE.with(Cell::get)
}

/// 首次命中宿主默认位置:记住本线程并立即补发一次 OPEN,让当前这次组合
/// 也能拿到位置。系统光标同样标记为不可信。
fn note_host_default_position() {
    GUI_CARET_UNRELIABLE.with(|flag| flag.set(true));
    if IMM_CANDIDATE_HOST.with(|flag| !flag.replace(true)) {
        log("宿主未报插入点,补发 IMN_OPENCANDIDATE");
        post_imm_candidate(false);
    }
}

fn note_laid_out_composition() {
    if IMM_CANDIDATE_HOST.with(|flag| flag.replace(false)) {
        log("宿主恢复报位置,停止补发 IMN_OPENCANDIDATE");
        post_imm_close();
    }
}

/// 向本线程焦点窗口补发 IMN_OPENCANDIDATE;`then_close` 时紧跟一条关闭通知。
/// 用 Post 而非 Send:调用点在编辑会话内,同步送进宿主窗口过程有重入风险。
fn post_imm_candidate(then_close: bool) {
    if !imm_candidate_host() {
        return;
    }
    let hwnd = unsafe { GetFocus() };
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_IME_NOTIFY,
            WPARAM(IMN_OPENCANDIDATE as usize),
            LPARAM(1),
        );
        if then_close {
            let _ = PostMessageW(
                Some(hwnd),
                WM_IME_NOTIFY,
                WPARAM(IMN_CLOSECANDIDATE as usize),
                LPARAM(1),
            );
        }
    }
}

fn post_imm_close() {
    let hwnd = unsafe { GetFocus() };
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_IME_NOTIFY,
            WPARAM(IMN_CLOSECANDIDATE as usize),
            LPARAM(1),
        );
    }
}

/// 宿主经 `ImmSetCandidateWindow` 声明的候选窗落点。
///
/// 只认 CANDIDATEFORM:COMPOSITIONFORM 答的是组合窗位置,不少宿主给的是
/// 输入框左上角。`ptCurrentPos` 是客户区坐标,`GetWnd` 在 CUAS 下就是 IMC
/// 所属窗口。落点校验失败就返回 `None`,退回视图矩形,不用陈旧坐标。
///
/// 已知缺口:纯 AWT 重量级控件按顶层窗口客户区原点换算,而 IMC 可能属于
/// 子窗口,结果会整体偏一个子窗口偏移;Swing 的焦点代理窗口在 (0,0),两者等价。
fn imm_candidate_rect(hwnd: HWND, screen_ext: Option<RECT>) -> Option<(i32, i32, i32, i32)> {
    if hwnd.is_invalid() {
        return None;
    }
    let himc = unsafe { ImmGetContext(hwnd) };
    if himc.is_invalid() {
        return None;
    }
    let mut form = CANDIDATEFORM::default();
    let got = unsafe { ImmGetCandidateWindow(himc, 0, &mut form) }.as_bool();
    let _ = unsafe { ImmReleaseContext(hwnd, himc) };
    if !got {
        return None;
    }
    // CFS_DEFAULT 表示宿主没表态,ptCurrentPos 无意义。
    if form.dwStyle != CFS_POINT && form.dwStyle != CFS_CANDIDATEPOS && form.dwStyle != CFS_EXCLUDE
    {
        return None;
    }
    let ext = screen_ext?;
    if ext.right <= ext.left || ext.bottom <= ext.top {
        return None;
    }
    // CANDIDATEFORM 给的是客户区坐标。先换成屏幕坐标并转物理像素,再与
    // 同样是物理像素的 viewport 比较;高 DPI 下不能拿逻辑点直接比物理框。
    let mut pt = form.ptCurrentPos;
    if !unsafe { ClientToScreen(hwnd, &mut pt) }.as_bool() {
        return None;
    }
    let mut rect = RECT {
        left: pt.x,
        top: pt.y,
        right: pt.x.checked_add(1)?,
        bottom: pt.y,
    };
    to_physical_hwnd(hwnd, &mut rect);
    if rect.left < ext.left
        || rect.left > ext.right
        || rect.bottom < ext.top
        || rect.bottom > ext.bottom
    {
        return None;
    }
    // 先按落点本身判断是否在显示器上。补行高后矩形中心可能越过屏幕上沿,
    // 但那是合法的顶部位置,交给 Server 摆到光标下方。
    if !on_screen(&rect) {
        return None;
    }
    // 宿主的 DPI:Per-Monitor 进程按窗口取,未感知的进程按系统取,
    // 补出来的行高才能和换算后的物理坐标同一尺度。
    let dpi = if per_monitor_aware() {
        unsafe { GetDpiForWindow(hwnd) }
    } else {
        unsafe { GetDpiForSystem() }
    };
    let dpi = if dpi == 0 { 96 } else { dpi };
    let height = (20 * dpi as i32 / 96).max(1);
    rect.top = rect.bottom - height;
    Some((rect.left, rect.top, rect.right, rect.bottom))
}

/// 宿主进程不是 Per-Monitor DPI 感知时,TSF 返回的是宿主坐标空间的逻辑像素;
/// 候选窗进程是 Per-Monitor V2,不换算会在高缩放和副屏上偏移。
/// 换算失败就保留原值,宁可在老宿主上偏一点,也不能丢掉候选窗。
fn per_monitor_aware() -> bool {
    static AWARE: OnceLock<bool> = OnceLock::new();
    *AWARE.get_or_init(|| {
        unsafe { GetProcessDpiAwareness(None) }
            .is_ok_and(|awareness| awareness == PROCESS_PER_MONITOR_DPI_AWARE)
    })
}

fn to_physical_hwnd(hwnd: HWND, rect: &mut RECT) {
    if per_monitor_aware() {
        return;
    }
    let mut top_left = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut bottom_right = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    let converted = unsafe {
        LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut top_left).as_bool()
            && LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut bottom_right).as_bool()
    };
    if converted {
        rect.left = top_left.x;
        rect.top = top_left.y;
        rect.right = bottom_right.x;
        rect.bottom = bottom_right.y;
    }
}

/// 矩形中心是否落在真实显示器上。部分自绘宿主(全屏游戏、假文本 store)会
/// 成功返回屏幕外的常量矩形;这种坐标不能拿去摆候选窗,否则窗口会钉在
/// 屏幕角落。多屏副屏的负坐标仍会命中对应显示器。
fn on_screen(rect: &RECT) -> bool {
    let center = POINT {
        x: (i64::from(rect.left) + (i64::from(rect.right) - i64::from(rect.left)) / 2) as i32,
        y: (i64::from(rect.top) + (i64::from(rect.bottom) - i64::from(rect.top)) / 2) as i32,
    };
    !unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONULL) }.is_invalid()
}

/// 当前宿主线程的原生插入符矩形(屏幕坐标)。TSF 的 GetTextExt 在 Java/Swing
/// 和自绘编辑器里常失败,但同一线程的 Win32 插入符仍可能有效。
/// 取当前线程而非前台线程:焦点切换后前台线程可能已是别的应用。
///
/// 同一线程上也可能有别的窗口(工具栏、任务栏残留)持有光标;顶层的根窗口
/// 和焦点窗口不一致时不能采信,否则候选窗会跑到另一个窗口上。
fn gui_caret() -> Option<(i32, i32, i32, i32)> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let tid = unsafe { GetCurrentThreadId() };
    unsafe { GetGUIThreadInfo(tid, &mut info) }.ok()?;
    if info.hwndCaret.is_invalid() {
        return None;
    }
    let focus = unsafe { GetFocus() };
    if !focus.is_invalid() {
        let caret_root = unsafe { GetAncestor(info.hwndCaret, GA_ROOT) };
        let focus_root = unsafe { GetAncestor(focus, GA_ROOT) };
        if !caret_root.is_invalid() && !focus_root.is_invalid() && caret_root != focus_root {
            return None;
        }
    }
    let rect = info.rcCaret;
    if rect.right < rect.left || rect.bottom <= rect.top {
        return None;
    }
    // GUITHREADINFO.rcCaret 是 hwndCaret 的客户区坐标,不是屏幕坐标;
    // 不换算会把候选窗放到窗口左上角。
    let mut top_left = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut bottom_right = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    unsafe {
        if !ClientToScreen(info.hwndCaret, &mut top_left).as_bool()
            || !ClientToScreen(info.hwndCaret, &mut bottom_right).as_bool()
        {
            return None;
        }
    }
    let mut screen = RECT {
        left: top_left.x,
        top: top_left.y,
        right: bottom_right.x,
        bottom: bottom_right.y,
    };
    to_physical_hwnd(info.hwndCaret, &mut screen);
    let bounds = (screen.left, screen.top, screen.right, screen.bottom);
    if on_screen(&screen) {
        caret::anchor::usable_caret_rect(bounds, false)
    } else {
        None
    }
}

fn move_selection_to_end(context: &ITfContext, ec: u32, range: &ITfRange) -> Result<()> {
    let end = unsafe { range.Clone()? };
    unsafe { end.Collapse(ec, TF_ANCHOR_END)? };
    let selection = TF_SELECTION {
        range: ManuallyDrop::new(Some(end)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_END,
            fInterimChar: false.into(),
        },
    };
    // SetSelection 不接管 range 的所有权,之后手动释放。
    let result = unsafe { context.SetSelection(ec, std::slice::from_ref(&selection)) };
    drop(ManuallyDrop::into_inner(selection.range));
    result
}

/// 应用强行终止组句(切窗口等):清本地组句并通知 Server。
#[implement(ITfCompositionSink, Agile = false)]
struct CompositionSink {
    state: ApartmentState<CompositionSinkState>,
}

struct CompositionSinkState {
    shared: Rc<Shared>,
    client: SharedClient,
    session: u64,
    context: ITfContext,
}

impl ITfCompositionSink_Impl for CompositionSink_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _composition: Ref<ITfComposition>,
    ) -> Result<()> {
        self.state.call(|state| {
            // 旧输入框的组句被终止时,当前输入框可能已经起了新组句;不能清掉新状态。
            let ours = state
                .shared
                .composition_context
                .borrow()
                .as_ref()
                .is_some_and(|owner| owner.as_raw() == state.context.as_raw());
            if !ours || !is_write_context(&state.shared, &state.context) {
                return Ok(());
            }
            log("组句被应用终止,清状态");
            state.shared.clear_ranges();
            state.shared.input_active.set(false);
            clear_composition(&state.shared);
            state.shared.touch();
            let mut guard = state.client.borrow_mut();
            if let Some(c) = guard.as_mut() {
                let _ = c.round_trip(&Request::CompositionTerminated {
                    session: state.session,
                });
            }
            Ok(())
        })
    }
}
