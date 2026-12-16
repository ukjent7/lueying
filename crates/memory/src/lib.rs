//! 掠影记忆层:权限、隐私、作用域与提交事务。
//!
//! 本 crate 保持零运行时依赖。Phase 5A/5C 提供以下基础:
//!
//! * [`access`]：统一权限交集与 `Unknown` / `Private` 的 fail-closed 策略。
//! * [`event`]：冻结的提交/组合/发布/记忆身份与事务状态词汇。
//! * [`transaction`]：幂等的 [`transaction::CommitLedger`]，决定学习增量何时
//!   可以执行。
//! * [`provenance`]：提交连续性锚点链与派生贡献账本，决定撤回时哪些
//!   派生结果必须一起撤销。
//! * [`retention`]：经过验证的幂律记忆曲线与作用域收益去重融合。
//! * [`index`]：不可变、有界、确定性的只读记忆索引(词、原串、词序、整句确认)。
//! * [`consolidate`]：有界 Inbox、高风险内容过滤与确定性增量整理器；
//!   幂等防重放、精确撤回、墓碑与只读快照修订。
//! * [`snapshot`]：版本化二进制快照格式与「墓碑优先」的崩溃恢复入口。
//!
//! 个人证据分量拆分(T13)、阴影评测(T14)与自动跨域晋升/T17 排序接入
//! 不在本 crate 预置空实现。

pub mod access;
pub mod consolidate;
pub mod event;
pub mod index;
pub mod provenance;
pub mod retention;
pub mod snapshot;
pub mod transaction;
