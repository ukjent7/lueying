//! Caps Lock 模式切换的纯状态机。
//!
//! Caps 亮灯 = 临时英文;灭灯回到亮灯前的模式。TSF 的 `OnTestKeyUp` 与
//! `OnKeyUp` 都会到达,同一 Caps 状态只处理一次。关键约束:只有 `SetMode`
//! 成功才消费这次状态——Server 不在时请求失败,下一次抬键必须还能重试。
//!
//! 这里不碰 Win32、不发请求,Linux 上可穷举验证。

/// 跨按键保存的 Caps 状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CapsState {
    /// 上一次成功处理过的 Caps 亮灭状态。
    pub(crate) seen: Option<bool>,
    /// 亮灯前的模式,灭灯时恢复。
    pub(crate) restore: Option<bool>,
}

/// 一次待发送的 `SetMode` 及其成功后要落地的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapsPlan {
    /// 请求里的目标模式。
    pub(crate) chinese: bool,
    /// `SetMode` 成功后的新状态;失败时保持原状态。
    pub(crate) after: CapsState,
}

/// 激活时按当前 Caps 与模式初始化状态。
pub(crate) fn activate(caps: bool, current_chinese: bool) -> CapsState {
    CapsState {
        seen: Some(caps),
        restore: caps.then_some(current_chinese),
    }
}

/// 计算这次 Caps 抬键要不要发 `SetMode`。同一状态已成功处理过则返回 `None`。
pub(crate) fn plan(state: CapsState, current_chinese: bool, caps_bit: bool) -> Option<CapsPlan> {
    if state.seen == Some(caps_bit) {
        return None;
    }
    let (chinese, restore) = if caps_bit {
        // 亮灯:记下当前模式,临时进英文。
        (false, Some(state.restore.unwrap_or(current_chinese)))
    } else {
        // 灭灯:回到亮灯前的模式;没有记录时按默认中文。
        (state.restore.unwrap_or(true), None)
    };
    Some(CapsPlan {
        chinese,
        after: CapsState {
            seen: Some(caps_bit),
            restore,
        },
    })
}

/// 把请求结果并入状态:只有成功才消费这次 Caps 状态。
pub(crate) fn settle(state: CapsState, plan: CapsPlan, success: bool) -> CapsState {
    if success { plan.after } else { state }
}

/// 模拟一次抬键 + 请求结果,返回新状态。
#[cfg(test)]
fn step(state: CapsState, current_chinese: bool, caps_bit: bool, request_ok: bool) -> CapsState {
    match plan(state, current_chinese, caps_bit) {
        Some(plan) => settle(state, plan, request_ok),
        None => state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEEN: [Option<bool>; 3] = [None, Some(false), Some(true)];
    const RESTORE: [Option<bool>; 3] = [None, Some(false), Some(true)];
    const MODES: [bool; 2] = [false, true];
    const BITS: [bool; 2] = [false, true];
    const RESULTS: [bool; 2] = [false, true];

    /// 穷举 `(mode, caps_restore, caps_bit, request_result)`:请求失败必须
    /// 原样保留状态,且下一次同一 Caps 状态仍可重试。
    #[test]
    fn failed_set_mode_never_consumes_the_caps_transition() {
        for mode in MODES {
            for restore in RESTORE {
                for seen in SEEN {
                    let initial = CapsState { seen, restore };
                    for caps_bit in BITS {
                        let planned = plan(initial, mode, caps_bit);
                        assert_eq!(
                            planned.is_none(),
                            seen == Some(caps_bit),
                            "seen={seen:?} caps={caps_bit} 时是否该发请求不对"
                        );

                        for request_ok in RESULTS {
                            let after = step(initial, mode, caps_bit, request_ok);
                            match planned {
                                None => assert_eq!(
                                    after, initial,
                                    "同一 Caps 状态已处理过,请求结果不得改状态"
                                ),
                                Some(applied) if request_ok => {
                                    assert_eq!(after, applied.after);
                                    assert_eq!(after.seen, Some(caps_bit));
                                    assert_eq!(
                                        plan(after, applied.chinese, caps_bit),
                                        None,
                                        "成功后同一 Caps 状态不能再消费一次"
                                    );
                                }
                                Some(applied) => {
                                    assert_eq!(after, initial, "请求失败不得改动 Caps 状态");
                                    assert_eq!(
                                        plan(after, mode, caps_bit),
                                        Some(applied),
                                        "请求失败后必须还能重试"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// 亮灯临时英文、灭灯恢复亮灯前的模式(默认中文)。
    #[test]
    fn caps_off_restores_the_mode_from_before_caps_on() {
        for mode in MODES {
            for restore in RESTORE {
                let initial = CapsState {
                    seen: Some(false),
                    restore,
                };
                let on = plan(initial, mode, true).expect("亮灯是新状态");
                let after_on = settle(initial, on, true);
                assert!(!on.chinese, "亮灯期间应临时英文");
                assert_eq!(
                    after_on.restore,
                    Some(restore.unwrap_or(mode)),
                    "亮灯要记下亮灯前的模式"
                );

                let off = plan(after_on, false, false).expect("灭灯是新状态");
                assert_eq!(
                    off.chinese,
                    after_on.restore.unwrap_or(true),
                    "灭灯回到亮灯前的模式,没有记录时默认中文"
                );
                let after_off = settle(after_on, off, true);
                assert_eq!(after_off.restore, None);
                assert_eq!(after_off.seen, Some(false));
            }
        }
    }

    /// 激活时 Caps 已经亮着:灭灯恢复激活时的模式,而不是默认中文。
    #[test]
    fn activation_while_caps_on_restores_activation_mode() {
        for mode in MODES {
            let state = activate(true, mode);
            let off = plan(state, false, false).expect("激活后第一次灭灯要处理");
            assert_eq!(off.chinese, mode);
        }
        assert_eq!(
            activate(false, true),
            CapsState {
                seen: Some(false),
                restore: None
            }
        );
    }

    /// 失败 -> 重试成功 -> 再重复,状态机只前进一次。
    #[test]
    fn retry_after_failure_then_success_is_idempotent() {
        let mut state = CapsState::default();
        state = step(state, true, true, false);
        assert_eq!(state.restore, None, "失败不能记下恢复值");
        state = step(state, true, true, true);
        assert_eq!(state.seen, Some(true));
        assert_eq!(state.restore, Some(true));
        let once = state;
        state = step(state, false, true, true);
        assert_eq!(state, once, "同一 Caps 状态处理成功后不再响应");
    }
}
