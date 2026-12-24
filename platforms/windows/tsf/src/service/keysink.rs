//! 键事件汇:焦点切换、按键下传与停顿泵的 TSF 接入。
//!
//! `service` 的子模块;`TextService_Impl`
//! 的私有字段经 `super::*` 取用,可见性与调用路径不变。

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::TextServices::ITfKeyEventSink_Impl;

use super::*;

/// 按键回调重入守卫:无论正常返回还是 panic 展开,都归还深度。
struct KeyGuard<'a>(&'a Shared);

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        self.0.key_leave();
    }
}

impl ITfKeyEventSink_Impl for TextService_Impl {
    /// 同一个应用里换输入框时线程焦点不变,由这条通知处理;失焦先落定拼音。
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        self.state.call(|state| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                state.focus_changed(self, fforeground.as_bool());
            }));
            Ok(())
        })
    }

    /// 所有键先过这里:问 Server 吃不吃;直通的键立即放行。
    fn OnTestKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        self.state.call(|state| {
            // 任何意外 panic 都不能穿过 COM 边界拖垮宿主进程。
            match catch_unwind(AssertUnwindSafe(|| {
                // 下一个请求发出前先清掉编辑会话攒下的写回证明。
                crate::client::flush_commit_acks(&state.shared, &state.client);
                // 重入保护:语言栏/模式回调在按键处理中重入时直接放行。
                if !state.shared.key_enter() {
                    return Ok(FALSE);
                }
                let _guard = KeyGuard(&state.shared);
                let vk = wparam.0 as u32;
                // 自驱键馈刚代驱过这个键,宿主又问一次:回放结论,不再往返 Server。
                if let Some(eaten) = crate::keyfeed::replay(vk, lparam.0) {
                    return Ok(eaten.into());
                }
                // 字符键按物理扫描码 + 当前布局翻译。
                let scan = ((lparam.0 >> 16) & 0xff) as u32;
                state.tap.note_down(vk);
                // 上一个键没被消费时留下的应答不能落到这个键头上(例如语言栏切换后按 Ctrl+C)。
                let stale = state
                    .pending
                    .borrow()
                    .as_ref()
                    .is_some_and(|pending| pending.vk != vk);
                if stale {
                    state.pending.borrow_mut().take();
                }
                if keys::is_shift(vk) || keys::is_caps(vk) {
                    // 单击判定与模式同步都在 keyup。
                    return Ok(FALSE);
                }
                // Shift+Space 切全/半角:与微软拼音、水杉一致,不进入组句。
                if !state.secure.get() && vk == 0x20 && keys::shift_down() && !keys::command_mods()
                {
                    let Ok(context) = pic.ok() else {
                        return Ok(FALSE);
                    };
                    if crate::context::keyboard_disabled(context) {
                        return Ok(FALSE);
                    }
                    let Some(reply) = state.request(Request::ToggleFullwidth {
                        session: state.shared.session,
                    }) else {
                        // 已经完整写出但没拿到应答:服务端可能已经切换,绝不本地透传
                        // 这个空格(会多打一个空格);吃掉它,等下一轮 Sync 对齐。
                        if state.shared.take_consumed_unverified() {
                            log("切全角请求已消费待核实:吃掉该键");
                            state.shared.touch();
                            return Ok(true.into());
                        }
                        return Ok(FALSE);
                    };
                    // 先验票并入待应用;通过后才同步全局模式。
                    if !state.remember(context, reply, vk, true) {
                        return Ok(FALSE);
                    }
                    if let Some(pending) = state.pending.borrow().as_ref() {
                        state.adopt_mode(&pending.reply);
                    }
                    return Ok(true.into());
                }
                let Some(key) = state.mapped_key(vk, scan) else {
                    return Ok(FALSE);
                };
                let Ok(context) = pic.ok() else {
                    return Ok(FALSE);
                };
                // 密码框/空上下文:键全部放行,不组句。
                if crate::context::keyboard_disabled(context) {
                    return Ok(FALSE);
                }
                // 激活时可能还没有焦点;第一个按键到达时补挂当前输入框的布局监听。
                let stale = state
                    .layout
                    .borrow()
                    .as_ref()
                    .is_none_or(|(ctx, _, _)| ctx.as_raw() != context.as_raw());
                if stale {
                    state.unadvise_layout();
                    state.advise_layout_context(self, context);
                }
                // 首键前先排一次只读采集:能同步读到就用当前结果,读不到
                // 也不阻塞按键线程,仍以异步结果补齐。
                if !state.shared.composing() {
                    crate::context_probe::request(
                        context,
                        state.client_id.get(),
                        state.shared.session,
                        state.shared.clone(),
                        state.client.clone(),
                    );
                }
                let sequence = state.shared.key_sequence.get().checked_add(1).unwrap();
                state.shared.key_sequence.set(sequence);
                let mut op = lueying_protocol::v1::Operation::Key {
                    test: true,
                    sequence,
                    vk: vk as u16,
                    scan: scan as u16,
                    modifiers: u16::from(keys::shift_down())
                        | (u16::from(keys::command_mods()) << 1),
                    repeat: lparam.0 as u16,
                    key,
                };
                let Some(reply) = state.request(Request::V1 {
                    session: state.shared.session,
                    op: op.clone(),
                }) else {
                    // 请求已完整写出但应答丢失:服务端可能已消费这个键。
                    // 本地再打一遍会重复输入,所以吃掉它,由下一轮 Sync 对齐文档。
                    if state.shared.take_consumed_unverified() {
                        log("按键已消费待核实:吃掉该键,禁止本地重打");
                        state.shared.touch();
                        return Ok(true.into());
                    }
                    // Server 不在/请求未完整写出:全部放行(宁可英文直通,不能死键盘)。
                    return Ok(FALSE);
                };
                // 只记事件、开关与长度:上屏词与内联拼音绝不进日志。
                log(&format!(
                    "预演 vk={vk} 直通={} 中文={} 上屏段={} 内联字={}",
                    reply.passthrough,
                    reply.chinese,
                    crate::logfmt::commit_count(&reply.commits),
                    crate::logfmt::preedit_chars(&reply.preedit)
                ));
                // 英文模式下字母会直通,但语言栏仍要跟上全局模式。
                if reply.passthrough {
                    let verdict = state.verify_reply_now(&reply);
                    if !verdict.allows_global() {
                        return Ok(FALSE);
                    }
                    state.adopt_mode(&reply);
                    return Ok(FALSE);
                }
                // 先验票并入待应用;验票不过绝不消费这个键。
                if !state.remember(context, reply, vk, false) {
                    return Ok(FALSE);
                }
                if state.shared.paired_keys.get() {
                    if let lueying_protocol::v1::Operation::Key { test, .. } = &mut op {
                        *test = false;
                    }
                    if let Some(pending) = state.pending.borrow_mut().as_mut() {
                        pending.paired = Some((state.shared.connection_epoch.get(), op));
                    }
                    return Ok(true.into());
                }
                if let Some(pending) = state.pending.borrow().as_ref() {
                    state.adopt_mode(&pending.reply);
                }
                crate::context_probe::request(
                    context,
                    state.client_id.get(),
                    state.shared.session,
                    state.shared.clone(),
                    state.client.clone(),
                );
                Ok(true.into())
            })) {
                Ok(result) => result,
                Err(_) => {
                    log("按键预演 panic(已兜住)");
                    Ok(FALSE)
                }
            }
        })
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        self.state.call(|state| {
            match catch_unwind(AssertUnwindSafe(|| {
                // 下一个请求发出前先清掉编辑会话攒下的写回证明。
                crate::client::flush_commit_acks(&state.shared, &state.client);
                // 重入保护:同一键在预演/应用回调里重入时只走一次。
                if !state.shared.key_enter() {
                    return Ok(FALSE);
                }
                let _guard = KeyGuard(&state.shared);
                let vk = wparam.0 as u32;
                // 密码框/空上下文:即使预演阶段留下了应答,也不能把组句/上屏写进去。
                if let Ok(context) = pic.ok()
                    && crate::context::keyboard_disabled(context)
                {
                    state.pending.borrow_mut().take();
                    return Ok(FALSE);
                }
                let pending = {
                    let mut slot = state.pending.borrow_mut();
                    if slot.as_ref().is_some_and(|pending| pending.vk == vk) {
                        slot.take()
                    } else {
                        None
                    }
                };
                if let Some(pending) = pending {
                    // 切全角只消费 Shift+Space,不改文档;组句中的内联文本保持原样。
                    if pending.consume_only {
                        return Ok(true.into());
                    }
                    if let Some((connection, op)) = pending.paired {
                        let lueying_protocol::v1::Operation::Key {
                            scan,
                            repeat,
                            modifiers,
                            ..
                        } = &op
                        else {
                            return Ok(FALSE);
                        };
                        let cur_mods =
                            u16::from(keys::shift_down()) | (u16::from(keys::command_mods()) << 1);
                        let cur_scan = ((lparam.0 >> 16) & 255) as u16;
                        let cur_repeat = lparam.0 as u16;
                        let mismatch = if !pic
                            .ok()
                            .is_ok_and(|c| c.as_raw() == pending.context.as_raw())
                        {
                            Some("ctx")
                        } else if connection != state.shared.connection_epoch.get() {
                            Some("conn")
                        } else if state.client.borrow().is_none() {
                            Some("client")
                        } else if *scan != cur_scan {
                            Some("scan")
                        } else if *repeat != cur_repeat {
                            Some("repeat")
                        } else if *modifiers != cur_mods {
                            Some("mod")
                        } else {
                            None
                        };
                        if let Some(reason) = mismatch {
                            log(&format!("应用(配对) vk={vk} 拒配 reason={reason}"));
                            return Ok(FALSE);
                        }
                        if let Some(reply) = state.request(Request::V1 {
                            session: state.shared.session,
                            op,
                        }) {
                            if reply.passthrough {
                                log(&format!("应用(配对) vk={vk} 直通=true"));
                                return Ok(FALSE);
                            }
                            log(&format!(
                                "应用 vk={vk} 上屏段={} 内联字={}",
                                crate::logfmt::commit_count(&reply.commits),
                                crate::logfmt::preedit_chars(&reply.preedit)
                            ));
                            if reply
                                .ext
                                .as_ref()
                                .is_some_and(|e| e.error == "v1-input-limit")
                            {
                                unsafe {
                                    let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(
                                        windows::Win32::UI::WindowsAndMessaging::MB_ICONWARNING,
                                    );
                                }
                            }
                            state.apply(&pending.context, &reply, Some(vk));
                        } else {
                            log(&format!("应用(配对) vk={vk} 无应答"));
                        }
                        return Ok(true.into());
                    }
                    // 同上:只记段数与字数,不记文字。
                    log(&format!(
                        "应用 vk={vk} 上屏段={} 内联字={}",
                        crate::logfmt::commit_count(&pending.reply.commits),
                        crate::logfmt::preedit_chars(&pending.reply.preedit)
                    ));
                    state.apply(&pending.context, &pending.reply, Some(pending.vk));
                    return Ok(true.into());
                }
                Ok(FALSE)
            })) {
                Ok(result) => result,
                Err(_) => {
                    log("按键应用 panic(已兜住)");
                    Ok(FALSE)
                }
            }
        })
    }

    fn OnTestKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, _lparam: LPARAM) -> Result<BOOL> {
        self.state.call(|state| {
            // 预演阶段对每个键都会调用;Shift/Caps 只在这里能收到抬起。
            state.key_up(pic, wparam.0 as u32)
        })
    }

    fn OnKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, _lparam: LPARAM) -> Result<BOOL> {
        self.state.call(|state| {
            // 被吃掉的键在应用阶段还会经过这里。
            state.key_up(pic, wparam.0 as u32)
        })
    }

    fn OnPreservedKey(&self, _pic: Ref<ITfContext>, rguid: *const GUID) -> Result<BOOL> {
        self.state.call(|state| {
            if rguid.is_null() || unsafe { *rguid } != GUID_PRESERVED_PUNCT {
                return Ok(FALSE);
            }
            let handled = catch_unwind(AssertUnwindSafe(|| {
                // 开关写回配置并让 Server 立即生效;组件组合不受影响。
                log("保留键 Ctrl+.");
                state.request(Request::TogglePunct).is_some()
            }))
            .unwrap_or(false);
            log(&format!("保留键 Ctrl+. 应答={handled}"));
            // Server 不在时把键还给应用,不能静默吞掉。
            Ok(handled.into())
        })
    }
}
