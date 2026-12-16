//! 会话实例的世代号:同一线程号重连后,旧实例的后台决策必须作废。
//!
//! 会话以 TSF 宿主线程号作键。Server 重启或 DLL 重连时,同一个键会拿到
//! 一个新的会话实例,而 `revision` / `context_seq` 都从 0 重新数起;只比
//! 这些计数,上一实例发出的决策就可能落到新实例上。每个实例建好时从单调
//! 计数器领一个 `incarnation`,后台任务把它连同会话号一起带上,落地前核对。
//!
//! 这一份与窗口系统无关:常驻服务用它,Linux 单测用同一份代码证明隔离。

use std::sync::atomic::{AtomicU64, Ordering};

use lueying_core::Engine;

/// 单调世代号发号器;只增不减,进程生命周期内不回收。
#[derive(Debug, Default)]
pub struct Incarnations(AtomicU64);

impl Incarnations {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// 给一个新会话实例发号;从 1 开始,0 保留给「没有实例」。
    pub fn issue(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// 一次后台决策的租约:发起时那个会话实例。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    session: u64,
    incarnation: u64,
}

impl Lease {
    pub const fn new(session: u64, incarnation: u64) -> Self {
        Self {
            session,
            incarnation,
        }
    }

    pub const fn session(self) -> u64 {
        self.session
    }

    pub const fn incarnation(self) -> u64 {
        self.incarnation
    }

    /// 租约是否仍属于当前实例。会话号相同还不够:重连后世代号会变,
    /// 而版本号/上下文序号可能正好走到同一个值。
    pub const fn is_instance(self, session: u64, incarnation: u64) -> bool {
        self.session == session && self.incarnation == incarnation
    }
}

/// 落地前的实时会话状态;只借用引擎,不复制候选。
pub struct Live<'a> {
    pub session: u64,
    pub incarnation: u64,
    pub expanded: bool,
    /// 当前 Context 序号;中途换了输入范围就作废旧决策。
    pub context_seq: u64,
    /// 焦点代次;换窗口/输入框后旧决策作废。
    pub context_epoch: u64,
    /// 上下文锚点版本;光标/选区/局部提交变化后旧决策作废。
    pub anchor_revision: u64,
    pub engine: &'a Engine,
}

/// 会话状态是否要求冻结整帧重排:网格展开、翻页、高亮。
///
/// 置顶/快捷首位**不在**冻结条件里:用户显式保护了首位,不代表竞争候选
/// 可以不参与模型评分。模型准入必须看到原始池里的竞争者,只有用户已经开始
/// 翻页或移动高亮(可见名单不再与旧决策对齐)时才整帧冻结。
pub const fn freezes_reordering(expanded: bool, page: usize, highlight: usize) -> bool {
    expanded || page != 0 || highlight != 0
}

/// 后台决策的落地门禁:租约 + 输入代次 + 发起时的引擎版本 + 隐私代次。
#[derive(Clone, Copy, Debug)]
pub struct Gate {
    lease: Lease,
    seq: u64,
    epoch: u64,
    anchor: u64,
    revision: u64,
    privacy_generation: u64,
}

impl Gate {
    pub const fn new(
        lease: Lease,
        seq: u64,
        epoch: u64,
        anchor: u64,
        revision: u64,
        privacy_generation: u64,
    ) -> Self {
        Self {
            lease,
            seq,
            epoch,
            anchor,
            revision,
            privacy_generation,
        }
    }

    /// 四道核对全过才允许落地:同一会话实例、输入范围没换、引擎状态没动、
    /// 隐私代次没变。
    pub fn applies(&self, live: Live<'_>) -> bool {
        self.lease.is_instance(live.session, live.incarnation)
            && !live.expanded
            && live.context_seq == self.seq
            && live.context_epoch == self.epoch
            && live.anchor_revision == self.anchor
            && live.engine.memory_access().privacy_generation == self.privacy_generation
            && lueying_rerank::settle::result_is_current(
                live.engine.revision(),
                self.revision,
                live.engine.page(),
                live.engine.highlight(),
                live.engine.composition().is_some(),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lueying_core::{Config, Engine, Key, PrivacyState};
    use lueying_dict::Dictionary;

    use super::*;

    /// 一份已成句的引擎:有组合、有候选、版本号非零。
    fn composed() -> Engine {
        let mut engine = Engine::new(Arc::new(Dictionary::builtin()), Config::default());
        for key in ['n', 'i', 'h', 'a', 'o'] {
            engine.process(Key::Letter(key));
        }
        engine
    }

    fn live<'a>(session: u64, incarnation: u64, engine: &'a Engine) -> Live<'a> {
        Live {
            session,
            incarnation,
            expanded: false,
            context_seq: 3,
            context_epoch: 1,
            anchor_revision: 2,
            engine,
        }
    }

    /// 用当前引擎的隐私代次签发门禁。
    fn gate_for(lease: Lease, seq: u64, epoch: u64, anchor: u64, engine: &Engine) -> Gate {
        Gate::new(
            lease,
            seq,
            epoch,
            anchor,
            engine.revision(),
            engine.memory_access().privacy_generation,
        )
    }

    #[test]
    fn incarnations_are_monotonic_and_unique_across_threads() {
        let issuer = Arc::new(Incarnations::new());
        assert_eq!(issuer.issue(), 1, "0 留给「没有实例」");
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let issuer = Arc::clone(&issuer);
                std::thread::spawn(move || (0..64).map(|_| issuer.issue()).collect::<Vec<_>>())
            })
            .collect();
        let mut seen: Vec<u64> = threads
            .into_iter()
            .flat_map(|thread| thread.join().expect("发号线程"))
            .collect();
        seen.sort_unstable();
        let last = 1 + 4 * 64;
        assert_eq!(seen.len(), 4 * 64);
        assert_eq!(seen.last(), Some(&last), "单调递增:最后一号是总次数");
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "不重号");
    }

    #[test]
    fn a_decision_never_lands_on_a_reconnected_session_with_matching_counters() {
        let engine = composed();
        let lease = Lease::new(7, 1);
        let gate = gate_for(lease, 3, 1, 2, &engine);
        assert!(gate.applies(live(7, 1, &engine)), "同一实例:照常落地");

        // 同线程号重连:新实例从同样的 revision/context_seq 开始。
        // 计数完全一样,只有 incarnation 不同。
        assert!(
            !gate.applies(live(7, 2, &engine)),
            "旧实例的决策不能落到替换会话上"
        );
        // 别的会话、别的实例同样不行。
        assert!(!gate.applies(live(8, 1, &engine)));
        assert!(!gate.applies(live(7, 0, &engine)));
    }

    #[test]
    fn every_older_incarnation_is_rejected_even_when_all_counters_agree() {
        let engine = composed();
        let gate = gate_for(Lease::new(7, 5), 3, 1, 2, &engine);
        for incarnation in 1..=8u64 {
            let applies = gate.applies(live(7, incarnation, &engine));
            assert_eq!(
                applies,
                incarnation == 5,
                "只有发起决策的那个实例能落地,incarnation={incarnation}"
            );
        }
    }

    #[test]
    fn a_changed_context_or_engine_state_still_blocks_the_same_instance() {
        let mut engine = composed();
        let gate = gate_for(Lease::new(7, 1), 3, 1, 2, &engine);
        assert!(gate.applies(live(7, 1, &engine)));
        let mut other_scope = live(7, 1, &engine);
        other_scope.context_seq = 4;
        assert!(!gate.applies(other_scope), "换了输入范围");
        let mut other_epoch = live(7, 1, &engine);
        other_epoch.context_epoch = 2;
        assert!(!gate.applies(other_epoch), "换了焦点代次");
        let mut moved = live(7, 1, &engine);
        moved.anchor_revision = 9;
        assert!(!gate.applies(moved), "光标/锚点已变化");
        let mut expanded = live(7, 1, &engine);
        expanded.expanded = true;
        assert!(!gate.applies(expanded), "棋盘展开时冻结重排");
        // 又敲了一个键:版本号变了,旧结果不能再落。
        engine.process(Key::Letter('a'));
        assert!(!gate.applies(live(7, 1, &engine)));

        // 用户已经移动高亮/翻页:晚到结果不得覆盖可见名单。
        let mut interactive = composed();
        assert!(interactive.candidates_detailed().len() > 1);
        let frozen = gate_for(Lease::new(7, 1), 3, 1, 2, &interactive);
        assert!(interactive.set_highlight(1));
        assert!(!frozen.applies(live(7, 1, &interactive)));
    }

    /// 隐私代次是会话门禁的一部分:切到私密/未知、再回到普通,旧决策一律作废。
    #[test]
    fn a_privacy_switch_rejects_results_from_the_previous_scope() {
        let mut engine = composed();
        let gate = gate_for(Lease::new(7, 1), 3, 1, 2, &engine);
        assert!(gate.applies(live(7, 1, &engine)));

        engine.set_privacy_mode(PrivacyState::Private);
        assert!(
            !gate.applies(live(7, 1, &engine)),
            "切到私密:隐私代次推进,旧决策不能落地"
        );

        engine.set_privacy_mode(PrivacyState::Unknown);
        assert!(
            !gate.applies(live(7, 1, &engine)),
            "切到未知:受限状态再次变化,代次继续推进"
        );

        engine.set_privacy_mode(PrivacyState::Normal);
        assert!(
            !gate.applies(live(7, 1, &engine)),
            "回到普通也是新代次,旧决策仍然作废"
        );

        // 新代次签发的门禁可以正常落地。
        let current = gate_for(Lease::new(7, 1), 3, 1, 2, &engine);
        assert!(current.applies(live(7, 1, &engine)));
    }

    /// 翻页/高亮/展开会冻结整帧;位位置顶不再让整池退出。
    #[test]
    fn paging_freezes_the_pool_but_a_pinned_leader_does_not() {
        let mut engine = composed();
        assert!(engine.candidates_detailed().len() > 1);
        let frozen = gate_for(Lease::new(7, 1), 3, 1, 2, &engine);

        assert!(engine.page_by(1), "候选足够翻到下一页");
        assert_ne!(engine.page(), 0);
        assert!(
            !frozen.applies(live(7, 1, &engine)),
            "翻页后晚到结果不得覆盖可见名单"
        );
        assert!(freezes_reordering(false, engine.page(), engine.highlight()));

        let mut expanded = live(7, 1, &engine);
        expanded.expanded = true;
        assert!(!frozen.applies(expanded));

        // 置顶首位:用户显式保护了首位,但竞争候选仍要参与模型评分。
        let mut pinned = composed();
        assert!(pinned.pin(0), "置顶首位候选");
        assert!(
            pinned
                .candidates_detailed()
                .iter()
                .any(|candidate| candidate.pinned || candidate.quick),
            "前提:存在置顶首位"
        );
        assert_eq!(pinned.highlight(), 0);
        assert_eq!(pinned.page(), 0);
        assert!(
            !freezes_reordering(false, pinned.page(), pinned.highlight()),
            "置顶/快捷首位不能冻结整池"
        );
        let pinned_gate = gate_for(Lease::new(7, 1), 3, 1, 2, &pinned);
        assert!(
            pinned_gate.applies(live(7, 1, &pinned)),
            "置顶首位时迟到决策仍可落地"
        );
    }
}
