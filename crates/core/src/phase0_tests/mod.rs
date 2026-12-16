//! Phase 0 专项回归:五组问题场景、整词屏蔽能力与追踪归因。
//!
//! 所有测试都只观察现有排序,不修改解码或重排决定。真实资产不在仓库里时,
//! 依赖生产词典/搭配表的用例明确跳过,不会悄悄改用测试词典冒充生产结果。

pub(crate) mod common;
mod conditional_eval;
mod q1_english;
mod q2_long_sentence;
mod q3_oral;
mod q4_context;
mod q5_masked;
mod trace_tests;
