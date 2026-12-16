//! 记忆曲线与作用域收益融合(规格 4.2 / 4.3 / 4.10)。
//!
//! 这里封装 `lueying-core` 已经验证的记忆数学,不新增可调参数:
//!
//! * 保持率 `R(t, S) = (1 + (19/81)·t/S)^-0.5`。常数 19/81 由
//!   「`t = S` 时保持率 0.9」反解而来,`S` 的单位是天。
//! * 有效层级 `max(0, uses·R - 1)`:首次使用只是曝光,不算证据。
//! * 纠正证据按半衰期衰减,默认 42 天。
//! * 作用域收益 `max(global, domain) + λ·independent`;不能证明来源
//!   独立时 `independent = 0`,直接取最大值,同一事件绝不重复计分。
//!
//! 本模块只做纯计算,不读时钟、不碰词库。

/// 一天的秒数。索引里的 `last_seen` 用绝对秒,曲线计算用天。
pub const SECS_PER_DAY: u64 = 86_400;

/// 纠正证据的默认半衰期(天)。与 `lueying-core` 的既有配置一致。
pub const DEFAULT_CORRECTION_HALF_LIFE_DAYS: f64 = 42.0;

/// FSRS 幂律遗忘曲线的指数 `C = -0.5`。
pub const FORGET_C: f64 = -0.5;

/// `F = 0.9^(1/C) - 1 = 19/81`。
pub const FORGET_F: f64 = 19.0 / 81.0;

/// 从 `last` 到 `now` 的天数;时钟回退按 0 处理。
pub fn days_between(last_secs: u64, now_secs: u64) -> f64 {
    now_secs.saturating_sub(last_secs) as f64 / SECS_PER_DAY as f64
}

/// 稳定度为 `stability` 天时,经过 `days` 天的保持率。
///
/// 边界按 fail-closed 处理:
/// * `days <= 0` 返回 1.0(刚用过);
/// * `stability <= 0`、非有限值或 `days` 非有限时返回 0.0,
///   宁可不给个人收益,也不产生 `NaN`/无限加分。
pub fn retention(days: f64, stability: f64) -> f64 {
    if days.is_nan() || !days.is_finite() {
        return 0.0;
    }
    if days <= 0.0 {
        return 1.0;
    }
    if !stability.is_finite() || stability <= 0.0 {
        return 0.0;
    }
    (1.0 + FORGET_F * days / stability).powf(FORGET_C)
}

/// 按使用次数与保持率计算有效层级:首次使用不计证据。
pub fn level(uses: u32, days: f64, stability: f64) -> f64 {
    if uses == 0 {
        return 0.0;
    }
    let kept = retention(days, stability);
    (f64::from(uses) * kept - 1.0).max(0.0)
}

/// 一次纠正证据的衰减系数:`half_life` 天前的权重减半。
///
/// `half_life <= 0`、非有限值或 `days` 为 `NaN` 时返回 0,
/// 与既有纠正记忆的保守行为一致;`days <= 0` 返回 1.0。
pub fn correction_decay(days: f64, half_life: f64) -> f64 {
    if days.is_nan() || !half_life.is_finite() || half_life <= 0.0 {
        return 0.0;
    }
    if days <= 0.0 {
        return 1.0;
    }
    0.5f64.powf(days / half_life)
}

/// 纠正证据的有效权重。单次纠正权重为 1,与既有实现保持一致。
pub fn corrected_level(count: u32, days: f64, half_life: f64) -> f64 {
    if count == 0 {
        return 0.0;
    }
    f64::from(count) * correction_decay(days, half_life)
}

/// 全局与分域收益的去重融合。
///
/// ```text
/// G_scope = max(G_global, G_domain) + λ · G_independent
/// ```
///
/// `independent` 只能包含来源集合不重叠的补充证据。无法证明独立时调用方
/// 必须传 0,或使用 [`fuse_scope_gain_unproven`] 直接取最大值。负值、
/// `NaN` 与非有限值都按 0 处理,避免把垃圾输入变成个人加分。
pub fn fuse_scope_gain(global: f64, domain: f64, independent: f64, lambda: f64) -> f64 {
    let base = finite_non_negative(global).max(finite_non_negative(domain));
    let lambda = finite_non_negative(lambda);
    let extra = finite_non_negative(independent) * lambda;
    base + extra
}

/// 无法证明来源独立时的保守融合:同一事件只取全局/分域的最大值。
pub fn fuse_scope_gain_unproven(global: f64, domain: f64) -> f64 {
    fuse_scope_gain(global, domain, 0.0, 0.0)
}

fn finite_non_negative(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-12;

    #[test]
    fn zero_elapsed_keeps_everything_and_first_use_is_not_evidence() {
        assert_eq!(retention(0.0, 2.0), 1.0);
        assert_eq!(retention(-1.0, 2.0), 1.0);
        assert_eq!(level(0, 0.0, 2.0), 0.0);
        assert_eq!(level(1, 0.0, 2.0), 0.0, "首次使用只是曝光");
        assert_eq!(level(3, 0.0, 2.0), 2.0);
    }

    #[test]
    fn non_positive_or_non_finite_stability_never_yields_gain() {
        for stability in [0.0, -1.0, f64::NAN, f64::NEG_INFINITY] {
            assert_eq!(retention(1.0, stability), 0.0, "stability={stability:?}");
            assert_eq!(level(9, 1.0, stability), 0.0);
        }
        // 无穷稳定度是非有限值,按 fail-closed 处理。
        assert_eq!(retention(1.0, f64::INFINITY), 0.0);
    }

    #[test]
    fn stability_point_is_ninety_percent_retention() {
        // 规格常数:t = S 时保持率恰为 0.9。
        assert!((retention(5.0, 5.0) - 0.9).abs() < EPS);
        assert!((retention(10.0, 5.0) - (1.0 + 2.0 * FORGET_F).powf(FORGET_C)).abs() < EPS);
        // 稳定度翻倍,同样经过 5 天时保持得更多。
        assert!(retention(5.0, 10.0) > retention(5.0, 5.0));
    }

    #[test]
    fn correction_half_life_defaults_to_six_weeks() {
        assert_eq!(DEFAULT_CORRECTION_HALF_LIFE_DAYS, 42.0);
        assert!((correction_decay(42.0, DEFAULT_CORRECTION_HALF_LIFE_DAYS) - 0.5).abs() < EPS);
        assert!((correction_decay(84.0, DEFAULT_CORRECTION_HALF_LIFE_DAYS) - 0.25).abs() < EPS);
        assert_eq!(correction_decay(0.0, 42.0), 1.0);
        assert_eq!(correction_decay(-7.0, 42.0), 1.0);
        assert_eq!(correction_decay(42.0, 0.0), 0.0);
        assert_eq!(correction_decay(42.0, f64::NAN), 0.0);
        assert_eq!(corrected_level(0, 42.0, 42.0), 0.0);
        assert_eq!(corrected_level(2, 0.0, 42.0), 2.0);
    }

    #[test]
    fn same_source_is_counted_once() {
        // 无法证明独立:同一事件只取最大值,不能把全局与分域相加。
        assert_eq!(fuse_scope_gain_unproven(3.0, 5.0), 5.0);
        assert_eq!(fuse_scope_gain_unproven(5.0, 3.0), 5.0);
        assert_eq!(fuse_scope_gain_unproven(5.0, 5.0), 5.0);
        assert_eq!(
            fuse_scope_gain(3.0, 5.0, 0.0, 0.5),
            fuse_scope_gain_unproven(3.0, 5.0)
        );
    }

    #[test]
    fn independent_sources_add_only_the_lambda_weighted_extra() {
        assert!((fuse_scope_gain(3.0, 5.0, 2.0, 0.5) - 6.0).abs() < EPS);
        assert!((fuse_scope_gain(3.0, 5.0, 2.0, 0.0) - 5.0).abs() < EPS);
        // 垃圾输入不会产生负分或 NaN。
        assert_eq!(fuse_scope_gain(f64::NAN, -4.0, f64::NAN, 0.5), 0.0);
        assert_eq!(fuse_scope_gain(1.0, 2.0, -9.0, 0.5), 2.0);
        assert_eq!(fuse_scope_gain(1.0, 2.0, 9.0, -0.5), 2.0);
    }

    #[test]
    fn day_conversion_saturates_on_clock_rollback() {
        assert_eq!(days_between(0, SECS_PER_DAY), 1.0);
        assert_eq!(days_between(SECS_PER_DAY, 0), 0.0);
        assert_eq!(days_between(7, 7), 0.0);
    }
}
