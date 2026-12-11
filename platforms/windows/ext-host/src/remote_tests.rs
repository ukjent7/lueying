//! 等待表的出口状态机:应答、写失败、超时、取消都必须移除条目。

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use lueying_ext::host::Done;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    Reply,
    SendFailure,
    Timeout,
    Cancel,
}

const EXITS: [Exit; 4] = [Exit::Reply, Exit::SendFailure, Exit::Timeout, Exit::Cancel];

/// 登记三条请求,返回等待表与每个请求的完成接收端。
fn register(pending: &Pending, id: u64, deadline: Instant) -> Receiver<Result<String, String>> {
    let (done, answer) = Done::channel();
    pending.register_until(id, done, deadline);
    answer
}

/// 执行一个出口;返回是否真的结算了条目(重复操作返回 false)。
fn apply(pending: &Pending, id: u64, exit: Exit, deadline: Instant) -> bool {
    match exit {
        Exit::Reply => pending.reply(id, Ok("ok".to_string())),
        Exit::SendFailure => pending.fail(id, "发送失败".to_string()),
        Exit::Timeout => pending.expire(deadline) > 0,
        Exit::Cancel => pending.cancel(id, "已取消"),
    }
}

#[test]
fn reply_removes_and_forwards_result() {
    let pending = Pending::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let answer = register(&pending, 7, deadline);
    assert_eq!(pending.len(), 1);
    assert!(pending.reply(7, Ok("值".to_string())));
    assert_eq!(pending.len(), 0);
    assert_eq!(answer.recv().unwrap(), Ok("值".to_string()));
}

#[test]
fn send_failure_removes_and_reports_error() {
    let pending = Pending::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let answer = register(&pending, 8, deadline);
    assert!(pending.fail(8, "管道已关".to_string()));
    assert_eq!(pending.len(), 0);
    assert_eq!(answer.recv().unwrap(), Err("管道已关".to_string()));
}

#[test]
fn timeout_does_not_fire_early_and_then_removes() {
    let pending = Pending::default();
    let now = Instant::now();
    let answer = register(&pending, 9, now + Duration::from_secs(10));
    assert_eq!(pending.expire(now), 0);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.expire(now + Duration::from_secs(10)), 1);
    assert_eq!(pending.len(), 0);
    assert_eq!(answer.recv().unwrap(), Err("服务端应答超时".to_string()));
}

#[test]
fn cancellation_removes_and_reports_error() {
    let pending = Pending::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let answer = register(&pending, 10, deadline);
    assert!(pending.cancel(10, "扩展已卸载"));
    assert_eq!(pending.len(), 0);
    assert_eq!(answer.recv().unwrap(), Err("扩展已卸载".to_string()));
}

#[test]
fn duplicate_exit_is_a_noop() {
    let pending = Pending::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let answer = register(&pending, 11, deadline);
    assert!(pending.reply(11, Ok("一次".to_string())));
    assert!(!pending.reply(11, Ok("二次".to_string())));
    assert!(!pending.cancel(11, "重复取消"));
    assert_eq!(pending.len(), 0);
    // 只应有一条完成消息;拿第二次会等到断连错误。
    assert_eq!(answer.recv().unwrap(), Ok("一次".to_string()));
    assert!(answer.recv().is_err());
}

/// 四条出口的所有 4 步组合 × 三条请求,穷举等待表不泄漏、每条恰好结算一次。
#[test]
fn every_exit_sequence_leaves_zero_entries() {
    let ids = [1_u64, 2, 3];
    let now = Instant::now();
    for first in EXITS {
        for second in EXITS {
            for third in EXITS {
                for fourth in EXITS {
                    let sequence = [first, second, third, fourth];
                    let pending = Pending::default();
                    let answers: Vec<_> =
                        ids.iter().map(|id| register(&pending, *id, now)).collect();
                    // 超时是整个等待表的出口:所有未结算条目一起到期。
                    let mut unresolved: Vec<u64> = ids.to_vec();
                    let mut replied = [false; 3];

                    for (step, exit) in sequence.iter().copied().enumerate() {
                        let index = step % ids.len();
                        let id = ids[index];
                        if exit == Exit::Timeout {
                            assert_eq!(pending.expire(now), unresolved.len());
                            unresolved.clear();
                        } else if let Some(position) =
                            unresolved.iter().position(|open| *open == id)
                        {
                            assert!(
                                apply(&pending, id, exit, now),
                                "{sequence:?}: {id} 没被 {exit:?} 结算"
                            );
                            unresolved.remove(position);
                            replied[index] = exit == Exit::Reply;
                        } else {
                            assert!(
                                !apply(&pending, id, exit, now),
                                "{sequence:?}: 已结算的 {id} 还能再次结算"
                            );
                        }
                        assert_eq!(pending.len(), unresolved.len());
                    }

                    // 没被四条出口碰到的请求由超时兜底。
                    assert_eq!(pending.expire(now), unresolved.len());
                    assert_eq!(pending.len(), 0);

                    for (index, answer) in answers.iter().enumerate() {
                        let got: Vec<_> = answer.try_iter().collect();
                        assert_eq!(
                            got.len(),
                            1,
                            "{sequence:?}: 请求 {} 结算次数不为 1",
                            ids[index]
                        );
                        if replied[index] {
                            assert!(got[0].is_ok(), "{sequence:?}: 应答结果丢了");
                        } else {
                            assert!(got[0].is_err(), "{sequence:?}: 失败被报成成功");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn cancel_all_drains_the_whole_table() {
    let pending = Pending::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    let first = register(&pending, 21, deadline);
    let second = register(&pending, 22, deadline);
    assert_eq!(pending.cancel_all("宿主退出"), 2);
    assert_eq!(pending.len(), 0);
    assert_eq!(first.recv().unwrap(), Err("宿主退出".to_string()));
    assert_eq!(second.recv().unwrap(), Err("宿主退出".to_string()));
}
