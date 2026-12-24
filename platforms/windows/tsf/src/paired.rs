//! 两次 TSF 回调共同描述一个键。只在预演时取键盘状态和消息计数。
use lueying_protocol::v1::Operation;

pub(crate) fn scan(lparam: isize) -> u16 {
    ((lparam >> 16) & 0xff) as u16
}

/// 调用方已核对 VK、上下文和连接,并一次性取走了待应用的预演。
/// repeat 是本次消息的计数,不是键的序号;SendInput 也可能省略扫描码。
/// 两边都给出扫描码时仍拒绝物理键冲突。不要重读可能已变化的修饰键,
/// Server 要求除 test 外的整个事件与预演一致。
pub(crate) fn into_apply(
    mut op: Operation,
    latest_sequence: u64,
    lparam: isize,
) -> Result<Operation, &'static str> {
    let Operation::Key {
        test,
        sequence,
        scan: original,
        ..
    } = &mut op
    else {
        return Err("op");
    };
    if !*test || *sequence != latest_sequence {
        return Err("sequence");
    }
    let current = scan(lparam);
    if *original != 0 && current != 0 && *original != current {
        return Err("scan");
    }
    *test = false;
    Ok(op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lueying_protocol::KeyMsg;

    fn preview(lp: isize) -> Operation {
        Operation::Key {
            test: true,
            sequence: 42,
            vk: 78,
            scan: scan(lp),
            modifiers: 1,
            repeat: lp as u16,
            key: KeyMsg::Letter('N'),
        }
    }

    #[test]
    fn different_message_counts_and_missing_scans_preserve_the_preview() {
        let n = 0x31 << 16;
        for (before, after) in [(0, 1), (1, 0), (n | 1, n | 3), (n | 2, 0), (0, n | 1)] {
            assert!(matches!(
                into_apply(preview(before), 42, after),
                Ok(Operation::Key {
                    test: false,
                    sequence: 42,
                    vk: 78,
                    scan: original,
                    modifiers: 1,
                    repeat,
                    key: KeyMsg::Letter('N'),
                }) if original == scan(before) && repeat == before as u16
            ));
        }
    }

    #[test]
    fn rejects_conflicting_scans_stale_sequences_and_replay() {
        let op = preview(0x310001);
        assert_eq!(into_apply(op.clone(), 42, 0x320001).unwrap_err(), "scan");
        assert_eq!(into_apply(op.clone(), 43, 0).unwrap_err(), "sequence");
        let applied = into_apply(op, 42, 0x310001).unwrap();
        assert!(into_apply(applied, 42, 0x310001).is_err());
    }
}
