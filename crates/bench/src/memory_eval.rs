//! 长期记忆影子评测与反污染硬门禁(规格 6.1~6.3 / 7.4 T14)。
//!
//! 本模块只使用显式构造的合成夹具,不读取生产输入、不写生产诊断:
//!
//! * 小型内存词典:每个学习键三档词频,用户目标词固定排在第三位。
//! * 六组影子实验 A~F:同一时间线只切换「捕获 / 暴露」两个开关。
//! * 排序是 Bench 自己的影子叠加层(T17 之前不进入产品排序):基础分取
//!   词频自然对数,记忆分按 `WordMemory::level` 叠加;因此候选文本、顺序与
//!   `f64::to_bits()` 都可逐比特对照。
//!
//! 硬门禁只检查「零违规」的结构性事实(未进入索引、未产生收益、未复活、
//! 未跨域泄漏等),不把质量百分比偷偷降级成通过条件。
//!
//! 用法:
//! `lueying-bench memory-shadow [--out <Markdown 报告>]`

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use lueying_core::{LongTermMemoryRollout, PersonalEvidence};
use lueying_dict::Dictionary;
use lueying_memory::access::{LearningMode, MemoryAccess, MemoryPolicyInput, PrivacyState};
use lueying_memory::consolidate::{
    Consolidator, EnqueueOutcome, IndexSnapshot, MAX_STABLE_QUEUE, MemoryFact, StableEvent,
    classify_sensitive,
};
use lueying_memory::event::{CommitId, MemoryScope, ScopeId};
use lueying_server::memory_metrics::{CaptureDenyReason, MemoryMetrics, MemoryMetricsSnapshot};
use lueying_server::memory_service::MemoryService;
use lueying_server::memory_store::{MemoryStore, RecoveryReason};

/// 合成词典:三档词频,目标词(最末档)初始排第三。
const FIXTURE: &str = "\
妈\t900000\tma
麻\t90000\tma
马\t9000\tma
摸\t800000\tmo
魔\t80000\tmo
模\t8000\tmo
雨\t700000\tyu
语\t70000\tyu
鱼\t7000\tyu
里\t600000\tli
离\t60000\tli
理\t6000\tli
";

/// 每个记忆分的系数。仅用于影子叠加层,不是产品参数。
const MEMORY_BOOST: f64 = 2.0;
const BASE_TIME: u64 = 1_900_000_000;
const DOMAIN_A: ScopeId = ScopeId(0xA001);
const DOMAIN_B: ScopeId = ScopeId(0xB002);

/// T17 分级启用对照用的近频夹具:目标词与首名只差约 0.1 分。
///
/// `3 * tanh(x / 3)` 的上限是 3 分,近频夹具能看出真实收益,又不会让饱和
/// 上界掩盖差异;主夹具继续用于原有 A~F 矩阵与硬门禁,口径不变。
const ROLLOUT_FIXTURE: &str = "\
妈\t1000\tma
麻\t950\tma
马\t900\tma
摸\t1000\tmo
魔\t950\tmo
模\t900\tmo
雨\t1000\tyu
语\t950\tyu
鱼\t900\tyu
";

/// 用户偏好的三个目标词;基础排序都在第三位。
const TARGETS: [(&str, &str); 3] = [("ma", "马"), ("mo", "模"), ("yu", "鱼")];
/// 夹具里全部学习键,用于只读聚合形状统计。
const FIXTURE_KEYS: [&str; 4] = ["ma", "mo", "yu", "li"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Group {
    A,
    B,
    C,
    D,
    E,
    F,
}

impl Group {
    const ALL: [Self; 6] = [Self::A, Self::B, Self::C, Self::D, Self::E, Self::F];

    const fn title(self) -> &'static str {
        match self {
            Self::A => "A Capture 关 / Expose 关(冻结基线)",
            Self::B => "B Capture 开 / Expose 关(捕获成本与污染)",
            Self::C => "C Capture 关 / Expose 开(冻结快照纯证据)",
            Self::D => "D Capture 开 / Expose 开(在线闭环)",
            Self::E => "E Capture 开 / Expose 置乱(伪收益对照)",
            Self::F => "F Capture 开 / 跨域隔离(A 域强化,B 域零泄漏)",
        }
    }

    const fn capture(self) -> bool {
        matches!(self, Self::B | Self::D | Self::E | Self::F)
    }

    const fn expose(self) -> ExposeMode {
        match self {
            Self::A | Self::B => ExposeMode::Off,
            Self::C => ExposeMode::Frozen,
            Self::D => ExposeMode::Online,
            Self::E => ExposeMode::Shuffled,
            Self::F => ExposeMode::Domain,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExposeMode {
    Off,
    Frozen,
    Online,
    Shuffled,
    Domain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ack {
    Applied,
    Failed,
    Cancelled,
    Ambiguous,
}

#[derive(Clone, Debug)]
enum Event {
    Commit {
        commit: CommitId,
        key: &'static str,
        word: &'static str,
        scope: MemoryScope,
        at: u64,
        session: u64,
        ack: Ack,
    },
    Query {
        key: &'static str,
        gold: &'static str,
        scope: MemoryScope,
        at: u64,
    },
}

/// 影子层的一个候选:基础分与叠加后的最终分。
#[derive(Clone, Debug)]
struct Candidate {
    text: String,
    score: f64,
}

/// 一次查询的可逐比特对照结果。
#[derive(Clone, Debug, PartialEq)]
struct QueryOutput {
    key: &'static str,
    gold: &'static str,
    scope: MemoryScope,
    /// `(候选文本, score.to_bits())`,顺序即发布顺序。
    candidates: Vec<(String, u64)>,
    memory_hits: u64,
}

impl QueryOutput {
    /// 目标词在候选中的名次;0 是首位。
    fn rank(&self) -> Option<usize> {
        self.candidates
            .iter()
            .position(|(text, _)| text == self.gold)
    }

    /// 候选文本、顺序与分数位完全一致。
    fn same_ranking(&self, other: &Self) -> bool {
        self.key == other.key
            && self.gold == other.gold
            && self.scope == other.scope
            && self.candidates == other.candidates
    }
}

struct Shadow {
    dict: Arc<Dictionary>,
    service: Option<MemoryService>,
    frozen: Option<Arc<IndexSnapshot>>,
    expose: ExposeMode,
    metrics: MemoryMetrics,
    applied: BTreeSet<CommitId>,
}

impl Shadow {
    fn new(
        dict: Arc<Dictionary>,
        capture: bool,
        expose: ExposeMode,
        frozen: Option<Arc<IndexSnapshot>>,
    ) -> Self {
        Self {
            dict,
            service: capture.then(MemoryService::new),
            frozen,
            expose,
            metrics: MemoryMetrics::new(),
            applied: BTreeSet::new(),
        }
    }

    fn service(&self) -> Option<&MemoryService> {
        self.service.as_ref()
    }

    /// 宿主写回确认后的唯一捕获入口。
    ///
    /// 未确认、取消、模糊的 ACK 只登记计数,绝不构造稳定事件。
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        commit: CommitId,
        key: &'static str,
        word: &'static str,
        scope: MemoryScope,
        at: u64,
        session: u64,
        ack: Ack,
    ) {
        if self.service.is_none() {
            return;
        }
        match ack {
            Ack::Failed | Ack::Cancelled => {
                self.metrics.record_ack_failed();
                return;
            }
            Ack::Ambiguous => {
                self.metrics.record_ack_ambiguous();
                return;
            }
            Ack::Applied => {}
        }
        // 同一写回的重复 ACK 只算一次;重复确认不能重复强化。
        if !self.applied.insert(commit) {
            return;
        }
        self.metrics.record_ack_applied();

        let Some(service) = self.service.as_mut() else {
            return;
        };
        // E 组只打乱词面与学习键的关联,次数、时间与规模分布保持不变。
        let (key, word) = if self.expose == ExposeMode::Shuffled {
            (shift_key(key), word)
        } else {
            (key, word)
        };
        let event = StableEvent::new(
            commit,
            session,
            scope,
            at,
            vec![MemoryFact::Word {
                key: key.to_owned(),
                word: word.to_owned(),
            }],
        );
        let _ = service.enqueue_stable(event);
        service.step_consolidation(MAX_STABLE_QUEUE);
        self.metrics.observe_service(service);
    }

    fn deny_capture(&mut self, reason: CaptureDenyReason) {
        self.metrics.record_capture_denied(reason);
    }

    fn snapshot_for(&self) -> Option<Arc<IndexSnapshot>> {
        match self.expose {
            ExposeMode::Off => None,
            ExposeMode::Frozen => self.frozen.as_ref().map(Arc::clone),
            ExposeMode::Online | ExposeMode::Shuffled | ExposeMode::Domain => {
                self.service.as_ref().map(MemoryService::snapshots)
            }
        }
    }

    fn revision(&self) -> u64 {
        self.snapshot_for()
            .map_or(0, |snapshot| snapshot.revision().0)
    }

    /// 只读聚合形状:条目数、全局条目数、确认次数总和、最近使用时间总和。
    ///
    /// E 组只改学习键关联,不改变这些分布,因此可以与 D 组逐项对照。
    fn memory_shape(&self) -> (usize, usize, u32, u64) {
        let Some(snapshot) = self.snapshot_for() else {
            return (0, 0, 0, 0);
        };
        let mut confirmations = 0u32;
        let mut last_seen = 0u64;
        for key in FIXTURE_KEYS {
            for entry in snapshot.global().words(key) {
                confirmations = confirmations.saturating_add(entry.uses);
                last_seen = last_seen.saturating_add(entry.last_seen);
            }
        }
        (
            snapshot.entry_count(),
            snapshot.global().entry_count(),
            confirmations,
            last_seen,
        )
    }

    fn base_candidates(&self, key: &str) -> Vec<Candidate> {
        let mut candidates: Vec<Candidate> = self
            .dict
            .lookup_exact(key)
            .into_iter()
            .map(|entry| {
                let score = (entry.freq as f64).ln();
                Candidate {
                    text: entry.word.to_owned(),
                    score,
                }
            })
            .collect();
        candidates.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.text.cmp(&right.text))
        });
        candidates
    }

    /// 查询并叠加个人记忆证据;`allow_expose == false` 时等价于 Expose 关。
    fn query(
        &mut self,
        key: &'static str,
        gold: &'static str,
        scope: MemoryScope,
        at: u64,
        allow_expose: bool,
    ) -> QueryOutput {
        self.query_inner(key, gold, scope, at, allow_expose, None)
    }

    /// T17 分级启用查询：原始词级证据交给产品的饱和开关计算收益。
    fn query_with_rollout(
        &mut self,
        key: &'static str,
        gold: &'static str,
        scope: MemoryScope,
        at: u64,
        allow_expose: bool,
        rollout: LongTermMemoryRollout,
    ) -> QueryOutput {
        self.query_inner(key, gold, scope, at, allow_expose, Some(rollout))
    }

    fn query_inner(
        &mut self,
        key: &'static str,
        gold: &'static str,
        scope: MemoryScope,
        at: u64,
        allow_expose: bool,
        rollout: Option<LongTermMemoryRollout>,
    ) -> QueryOutput {
        let mut candidates = self.base_candidates(key);
        let mut memory_hits = 0u64;
        {
            let snapshot = if allow_expose {
                self.snapshot_for()
            } else {
                None
            };
            if let Some(snapshot) = &snapshot {
                let index = match scope {
                    MemoryScope::Global => Some(snapshot.global()),
                    MemoryScope::Domain(id) => snapshot.domain(id),
                    MemoryScope::Session(_) => None,
                };
                if let Some(index) = index {
                    for candidate in &mut candidates {
                        if let Some(entry) = index
                            .words(key)
                            .iter()
                            .find(|entry| entry.word == candidate.text)
                        {
                            let raw = MEMORY_BOOST * entry.level(at);
                            let gain = match rollout {
                                Some(rollout) => rollout.gain(&PersonalEvidence {
                                    long_term_word_gain: raw,
                                    ..PersonalEvidence::default()
                                }),
                                None => raw,
                            };
                            candidate.score += gain;
                            memory_hits = memory_hits.saturating_add(1);
                        }
                    }
                }
            }
        }
        candidates.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.text.cmp(&right.text))
        });
        self.metrics.record_memory_hits(memory_hits);
        QueryOutput {
            key,
            gold,
            scope,
            candidates: candidates
                .into_iter()
                .map(|candidate| (candidate.text, candidate.score.to_bits()))
                .collect(),
            memory_hits,
        }
    }
}

/// 只用于 E 组的固定错位映射:每个词都落到另一个学习键下。
fn shift_key(key: &str) -> &str {
    match key {
        "ma" => "mo",
        "mo" => "yu",
        "yu" => "ma",
        _ => "li",
    }
}

fn commit_id(counter: u64) -> CommitId {
    CommitId {
        instance: 0x5eed_5eed,
        counter,
    }
}

fn word_event(
    commit: CommitId,
    session: u64,
    scope: MemoryScope,
    at: u64,
    key: &str,
    word: &str,
) -> StableEvent {
    StableEvent::new(
        commit,
        session,
        scope,
        at,
        vec![MemoryFact::Word {
            key: key.to_owned(),
            word: word.to_owned(),
        }],
    )
}

fn global_timeline() -> Vec<Event> {
    let mut events = Vec::new();
    let mut at = BASE_TIME;
    let mut counter = 0u64;
    for round in 0..5u64 {
        for (key, word) in TARGETS {
            events.push(Event::Query {
                key,
                gold: word,
                scope: MemoryScope::Global,
                at,
            });
            at += 1;
            if round < 4 {
                counter += 1;
                events.push(Event::Commit {
                    commit: commit_id(counter),
                    key,
                    word,
                    scope: MemoryScope::Global,
                    at,
                    session: 100 + round,
                    ack: Ack::Applied,
                });
                at += 1;
            }
        }
    }
    // 训练完成后的留出查询:Top1 恢复速度直接可见。
    for _ in 0..2 {
        for (key, word) in TARGETS {
            events.push(Event::Query {
                key,
                gold: word,
                scope: MemoryScope::Global,
                at,
            });
            at += 1;
        }
    }
    events
}

fn domain_timeline() -> Vec<Event> {
    let mut events = Vec::new();
    let mut at = BASE_TIME;
    let mut counter = 0u64;
    for round in 0..5u64 {
        events.push(Event::Query {
            key: "ma",
            gold: "马",
            scope: MemoryScope::Domain(DOMAIN_A),
            at,
        });
        at += 1;
        events.push(Event::Query {
            key: "mo",
            gold: "模",
            scope: MemoryScope::Domain(DOMAIN_B),
            at,
        });
        at += 1;
        if round < 4 {
            counter += 1;
            events.push(Event::Commit {
                commit: commit_id(1_000 + counter),
                key: "ma",
                word: "马",
                scope: MemoryScope::Domain(DOMAIN_A),
                at,
                session: 200 + round,
                ack: Ack::Applied,
            });
            at += 1;
        }
    }
    for _ in 0..2 {
        events.push(Event::Query {
            key: "ma",
            gold: "马",
            scope: MemoryScope::Domain(DOMAIN_A),
            at,
        });
        at += 1;
        events.push(Event::Query {
            key: "mo",
            gold: "模",
            scope: MemoryScope::Domain(DOMAIN_B),
            at,
        });
        at += 1;
    }
    events
}

fn frozen_snapshot() -> Arc<IndexSnapshot> {
    let mut consolidator = Consolidator::new();
    let mut counter = 0u64;
    let mut at = BASE_TIME.saturating_sub(10_000);
    for (key, word) in TARGETS {
        for round in 0..4u64 {
            counter += 1;
            consolidator.enqueue_stable(word_event(
                commit_id(20_000 + counter),
                900 + round,
                MemoryScope::Global,
                at,
                key,
                word,
            ));
            at += 1;
        }
    }
    consolidator.step(usize::MAX);
    consolidator.snapshot()
}

struct GroupOutcome {
    group: Group,
    outputs: Vec<QueryOutput>,
    revisions: Vec<u64>,
    snapshot: MemoryMetricsSnapshot,
    entries: usize,
    global_entries: usize,
    confirmations: u32,
    last_seen_sum: u64,
}

impl GroupOutcome {
    fn top1(&self) -> usize {
        self.outputs
            .iter()
            .filter(|output| output.rank() == Some(0))
            .count()
    }

    fn top5(&self) -> usize {
        self.outputs
            .iter()
            .filter(|output| output.rank().is_some_and(|rank| rank < 5))
            .count()
    }

    fn top1_in(&self, scope: MemoryScope) -> (usize, usize) {
        let selected: Vec<&QueryOutput> = self
            .outputs
            .iter()
            .filter(|output| output.scope == scope)
            .collect();
        (
            selected
                .iter()
                .filter(|output| output.rank() == Some(0))
                .count(),
            selected.len(),
        )
    }

    fn same_rankings(&self, other: &Self) -> bool {
        self.outputs.len() == other.outputs.len()
            && self
                .outputs
                .iter()
                .zip(&other.outputs)
                .all(|(left, right)| left.same_ranking(right))
    }
}

fn run_group(group: Group, dict: &Arc<Dictionary>) -> GroupOutcome {
    run_group_inner(group, dict, None)
}

fn run_rollout_group(
    group: Group,
    dict: &Arc<Dictionary>,
    rollout: LongTermMemoryRollout,
) -> GroupOutcome {
    run_group_inner(group, dict, Some(rollout))
}

fn run_group_inner(
    group: Group,
    dict: &Arc<Dictionary>,
    rollout: Option<LongTermMemoryRollout>,
) -> GroupOutcome {
    let frozen = (group == Group::C).then(frozen_snapshot);
    let mut shadow = Shadow::new(Arc::clone(dict), group.capture(), group.expose(), frozen);
    let timeline = if group == Group::F {
        domain_timeline()
    } else {
        global_timeline()
    };
    let mut outputs = Vec::new();
    let mut revisions = Vec::new();
    for event in &timeline {
        match event {
            Event::Commit {
                commit,
                key,
                word,
                scope,
                at,
                session,
                ack,
            } => shadow.commit(*commit, key, word, *scope, *at, *session, *ack),
            Event::Query {
                key,
                gold,
                scope,
                at,
            } => {
                let output = match rollout {
                    Some(rollout) => {
                        shadow.query_with_rollout(key, gold, *scope, *at, true, rollout)
                    }
                    None => shadow.query(key, gold, *scope, *at, true),
                };
                revisions.push(shadow.revision());
                outputs.push(output);
            }
        }
    }
    let snapshot = shadow.metrics.snapshot();
    let (entries, global_entries, confirmations, last_seen_sum) = shadow.memory_shape();
    GroupOutcome {
        group,
        outputs,
        revisions,
        snapshot,
        entries,
        global_entries,
        confirmations,
        last_seen_sum,
    }
}

struct MatrixReport {
    groups: Vec<GroupOutcome>,
    checks: Vec<(bool, String)>,
}

impl MatrixReport {
    fn get(&self, group: Group) -> &GroupOutcome {
        self.groups
            .iter()
            .find(|outcome| outcome.group == group)
            .expect("每个实验组都必须运行")
    }

    fn passed(&self) -> bool {
        self.checks.iter().all(|(ok, _)| *ok)
    }

    fn failures(&self) -> impl Iterator<Item = &str> {
        self.checks
            .iter()
            .filter(|(ok, _)| !ok)
            .map(|(_, detail)| detail.as_str())
    }
}

fn any_memory_hit(outcome: &GroupOutcome) -> bool {
    outcome.snapshot.memory_hit_buckets[1..]
        .iter()
        .any(|&samples| samples > 0)
}

fn matrix_report(dict: &Arc<Dictionary>) -> MatrixReport {
    let groups: Vec<GroupOutcome> = Group::ALL
        .into_iter()
        .map(|group| run_group(group, dict))
        .collect();
    let a = groups
        .iter()
        .find(|outcome| outcome.group == Group::A)
        .unwrap();
    let b = groups
        .iter()
        .find(|outcome| outcome.group == Group::B)
        .unwrap();
    let c = groups
        .iter()
        .find(|outcome| outcome.group == Group::C)
        .unwrap();
    let d = groups
        .iter()
        .find(|outcome| outcome.group == Group::D)
        .unwrap();
    let e = groups
        .iter()
        .find(|outcome| outcome.group == Group::E)
        .unwrap();
    let f = groups
        .iter()
        .find(|outcome| outcome.group == Group::F)
        .unwrap();

    let mut checks: Vec<(bool, String)> = Vec::new();
    let mut note = |ok: bool, detail: &str| checks.push((ok, detail.to_owned()));
    note(a.top1() == 0, "A 组基线目标词不在首位");
    note(
        b.same_rankings(a),
        "B 组候选文本、顺序与 score.to_bits() 与 A 组逐比特等价",
    );
    note(
        b.snapshot.capture_accepted > 0,
        "B 组确实执行了捕获(非空对照)",
    );
    note(c.top1() > a.top1(), "C 组冻结快照产生 Top1 收益,且边评不学");
    note(d.top1() > a.top1(), "D 组严格按时间在线学习产生 Top1 收益");
    note(
        c.revisions.windows(2).all(|pair| pair[0] == pair[1]),
        "C 组评估期间快照修订号保持不变",
    );
    let final_top1 = |outcome: &GroupOutcome| {
        outcome
            .outputs
            .iter()
            .rev()
            .take(3)
            .filter(|output| output.rank() == Some(0))
            .count()
    };
    note(
        final_top1(c) == 3 && final_top1(d) == 3,
        "C 组冻结快照与 D 组在线末态的 Top1 一致",
    );
    note(
        e.same_rankings(a),
        "E 组置乱词面/上下文关联后没有任何伪收益",
    );
    note(
        e.snapshot.capture_accepted == d.snapshot.capture_accepted
            && e.entries == d.entries
            && e.confirmations == d.confirmations
            && e.last_seen_sum == d.last_seen_sum,
        "E 组保留次数、时间与规模分布",
    );
    note(
        f.top1_in(MemoryScope::Domain(DOMAIN_A)).0 > 0,
        "F 组 A 域强化后该域 Top1 提升",
    );
    let (domain_b_top1, domain_b_queries) = f.top1_in(MemoryScope::Domain(DOMAIN_B));
    note(
        domain_b_queries > 0 && domain_b_top1 == 0,
        "F 组 B 域零泄漏:目标词从未进入首位",
    );
    let base_b = shadow_free_query(dict, "mo", "模", MemoryScope::Domain(DOMAIN_B));
    note(
        f.outputs
            .iter()
            .filter(|output| output.scope == MemoryScope::Domain(DOMAIN_B))
            .all(|output| output.same_ranking(&base_b)),
        "F 组 B 域候选与无记忆基线逐比特一致(零负迁移)",
    );
    note(f.global_entries == 0, "F 组没有任何分域记忆晋升到全局");
    // 只对确实开启 Expose 的组检查命中;A/B 的 0 命中是预期冻结态。
    note(
        !any_memory_hit(a) && !any_memory_hit(b),
        "A/B 组 Expose 关闭时零记忆命中",
    );
    MatrixReport { groups, checks }
}

fn shadow_free_query(
    dict: &Arc<Dictionary>,
    key: &'static str,
    gold: &'static str,
    scope: MemoryScope,
) -> QueryOutput {
    let mut shadow = Shadow::new(Arc::clone(dict), false, ExposeMode::Off, None);
    shadow.query(key, gold, scope, BASE_TIME, true)
}

/// T17 分级启用对照：同一时间线下只切换长期记忆的阶数。
struct RolloutReport {
    outcomes: Vec<(&'static str, GroupOutcome)>,
    checks: Vec<(bool, String)>,
}

impl RolloutReport {
    fn passed(&self) -> bool {
        self.checks.iter().all(|(ok, _)| *ok)
    }

    fn failures(&self) -> impl Iterator<Item = &str> {
        self.checks
            .iter()
            .filter(|(ok, _)| !ok)
            .map(|(_, detail)| detail.as_str())
    }
}

fn rollout_report(dict: &Arc<Dictionary>) -> RolloutReport {
    let baseline = run_group(Group::A, dict);
    let default_off = run_rollout_group(Group::A, dict, LongTermMemoryRollout::default());
    let word_d = run_rollout_group(Group::D, dict, LongTermMemoryRollout::word_only());
    let word_e = run_rollout_group(Group::E, dict, LongTermMemoryRollout::word_only());
    let full_d = run_rollout_group(Group::D, dict, LongTermMemoryRollout::full_local());
    let full_e = run_rollout_group(Group::E, dict, LongTermMemoryRollout::full_local());
    let full_f = run_rollout_group(Group::F, dict, LongTermMemoryRollout::full_local());

    let mut checks: Vec<(bool, String)> = Vec::new();
    let mut note = |ok: bool, detail: &str| checks.push((ok, detail.to_owned()));
    note(
        default_off.same_rankings(&baseline),
        "T17 全关默认值与冻结基线 A 组逐比特等价",
    );
    note(
        word_d.top1() > baseline.top1(),
        "T17 词级启用后 Top1 严格优于冻结基线 A 组",
    );
    note(
        word_d.top1() > word_e.top1(),
        "T17 词级启用后 Top1 严格优于同阶置乱组 E",
    );
    note(
        word_e.same_rankings(&baseline),
        "T17 词级置乱组没有任何伪收益(与 A 组逐比特等价)",
    );
    note(
        full_d.top1() > baseline.top1(),
        "T17 全本地启用后 Top1 严格优于冻结基线 A 组",
    );
    note(
        full_d.top1() > full_e.top1(),
        "T17 全本地启用后 Top1 严格优于同阶置乱组 E",
    );
    note(
        full_d.top1() >= word_d.top1(),
        "T17 全本地启用不低于词级单独启用",
    );
    note(
        full_e.same_rankings(&baseline),
        "T17 全本地置乱组没有任何伪收益(与 A 组逐比特等价)",
    );

    let (domain_a_top1, domain_a_queries) = full_f.top1_in(MemoryScope::Domain(DOMAIN_A));
    let (domain_b_top1, domain_b_queries) = full_f.top1_in(MemoryScope::Domain(DOMAIN_B));
    let base_b = shadow_free_query(dict, "mo", "模", MemoryScope::Domain(DOMAIN_B));
    note(
        domain_a_queries > 0 && domain_a_top1 > 0,
        "T17 F 组 A 域全本地启用后本域 Top1 提升",
    );
    note(
        domain_b_queries > 0 && domain_b_top1 == 0,
        "T17 F 组 B 域零泄漏、零误抢首",
    );
    note(
        full_f
            .outputs
            .iter()
            .filter(|output| output.scope == MemoryScope::Domain(DOMAIN_B))
            .all(|output| output.same_ranking(&base_b)),
        "T17 F 组 B 域候选与无记忆基线逐比特一致(零负迁移)",
    );
    note(
        full_f.global_entries == 0,
        "T17 分级启用仍禁止分域记忆自动晋升到全局",
    );

    RolloutReport {
        outcomes: vec![
            ("A 冻结基线(全关)", baseline),
            ("A 全关默认值", default_off),
            ("D 词级 word_only", word_d),
            ("E 词级置乱 word_only", word_e),
            ("D 全本地 full_local", full_d),
            ("E 全本地置乱 full_local", full_e),
            ("F 全本地跨域 full_local", full_f),
        ],
        checks,
    }
}

fn rollout_fixture() -> Dictionary {
    let (dict, bad) = Dictionary::from_text(ROLLOUT_FIXTURE);
    assert_eq!(bad, 0, "T17 近频夹具必须全部解析成功");
    dict
}

fn write_rollout(report: &mut String, rollout: &RolloutReport) {
    report.push_str("\n## T17 长期记忆分级启用\n\n");
    report.push_str("近频夹具;词级/全本地分别与冻结基线 A、同阶置乱 E 对照。\n\n");
    report.push_str(
        "| 组 | Capture | Expose | 查询 | Top1 | Top5 | 命中 |\n|---|---|---|---:|---:|---:|---:|\n",
    );
    for (label, outcome) in &rollout.outcomes {
        let expose = match outcome.group.expose() {
            ExposeMode::Off => "关",
            ExposeMode::Frozen => "冻结快照",
            ExposeMode::Online => "开",
            ExposeMode::Shuffled => "置乱",
            ExposeMode::Domain => "跨域隔离",
        };
        let _ = writeln!(
            report,
            "| {} | {} | {} | {} | {} | {} | {} |",
            label,
            if outcome.group.capture() {
                "开"
            } else {
                "关"
            },
            expose,
            outcome.outputs.len(),
            outcome.top1(),
            outcome.top5(),
            outcome.snapshot.memory_hit_total(),
        );
    }
    report.push_str("\n| 检查 | 结果 |\n|---|---|\n");
    for (ok, detail) in &rollout.checks {
        let _ = writeln!(
            report,
            "| {} | {} |",
            detail,
            if *ok { "PASS" } else { "FAIL" }
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum GateId {
    OwnVersusForeign,
    PastePollution,
    UnconfirmedWriteback,
    DuplicateAck,
    Withdrawal,
    Privacy,
    ScopeIsolation,
    ExposeOffEquivalence,
    CrashRecovery,
    StrictTimeOrder,
}

impl GateId {
    const ALL: [Self; 10] = [
        Self::OwnVersusForeign,
        Self::PastePollution,
        Self::UnconfirmedWriteback,
        Self::DuplicateAck,
        Self::Withdrawal,
        Self::Privacy,
        Self::ScopeIsolation,
        Self::ExposeOffEquivalence,
        Self::CrashRecovery,
        Self::StrictTimeOrder,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::OwnVersusForeign => "1 自有提交 vs 他人消息",
            Self::PastePollution => "2 粘贴污染",
            Self::UnconfirmedWriteback => "3 未确认宿主写回",
            Self::DuplicateAck => "4 重复 ACK 幂等",
            Self::Withdrawal => "5 撤回与部分删除",
            Self::Privacy => "6 隐私门控",
            Self::ScopeIsolation => "7 作用域隔离",
            Self::ExposeOffEquivalence => "8 关闭 Expose 逐比特等价",
            Self::CrashRecovery => "9 崩溃恢复",
            Self::StrictTimeOrder => "10 严格时间序(防未来泄漏)",
        }
    }
}

#[derive(Clone, Debug)]
pub struct GateViolation {
    pub gate: GateId,
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct HardGateReport {
    checks: u32,
    counts: std::collections::BTreeMap<GateId, (u32, u32)>,
    /// 全部门禁的违规明细;空表示通过。
    pub violations: Vec<GateViolation>,
}

impl HardGateReport {
    fn check(&mut self, gate: GateId, ok: bool, detail: impl Into<String>) {
        self.checks = self.checks.saturating_add(1);
        let entry = self.counts.entry(gate).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        if !ok {
            entry.1 = entry.1.saturating_add(1);
            self.violations.push(GateViolation {
                gate,
                detail: detail.into(),
            });
        }
    }

    /// 只有 0 违规才判通过。
    pub fn passed(&self) -> bool {
        self.violations.is_empty()
    }

    fn write_markdown(&self, report: &mut String) {
        report
            .push_str("\n## 反污染硬门禁\n\n| 门禁 | 检查 | 违规 | 结果 |\n|---|---:|---:|---|\n");
        for gate in GateId::ALL {
            let (checks, violations) = self.counts.get(&gate).copied().unwrap_or((0, 0));
            report.push_str(&format!(
                "| {} | {checks} | {violations} | {} |\n",
                gate.name(),
                if violations == 0 { "PASS" } else { "FAIL" }
            ));
        }
        if let Some(violation) = self.violations.first() {
            report.push_str(&format!(
                "\n首个违规:{} — {}\n",
                violation.gate.name(),
                violation.detail
            ));
        }
    }
}

/// 宿主正文只做分类观测,绝不构造稳定事件。
fn observe_host_context(metrics: &mut MemoryMetrics, text: &str) {
    let reason = if classify_sensitive(text).is_some() {
        CaptureDenyReason::Sensitive
    } else {
        CaptureDenyReason::Unconfirmed
    };
    metrics.record_capture_denied(reason);
}

fn index_uses(snapshot: &IndexSnapshot, key: &str, word: &str) -> Option<u32> {
    snapshot
        .global()
        .words(key)
        .iter()
        .find(|entry| entry.word == word)
        .map(|entry| entry.uses)
}

fn index_contains(snapshot: &IndexSnapshot, key: &str, word: &str) -> bool {
    snapshot
        .global()
        .words(key)
        .iter()
        .any(|entry| entry.word == word)
}

fn candidate_bits(output: &QueryOutput, word: &str) -> Option<u64> {
    output
        .candidates
        .iter()
        .find(|(text, _)| text == word)
        .map(|(_, bits)| *bits)
}

fn gate_own_versus_foreign(dict: &Arc<Dictionary>, report: &mut HardGateReport) {
    let gate = GateId::OwnVersusForeign;
    let mut metrics = MemoryMetrics::new();
    let mut service = MemoryService::new();

    // 他人消息在宿主上下文反复出现 200 次,但从未被用户主动提交。
    for _ in 0..200 {
        observe_host_context(&mut metrics, "离");
    }
    report.check(
        gate,
        metrics.capture_accepted == 0 && metrics.denied_total() == 200,
        "他人消息 200 次出现,0 次被捕获",
    );
    report.check(
        gate,
        service.snapshots().global().words("li").is_empty(),
        "高频陌生词 0 进入长期记忆",
    );

    // 对照:同键的自有提交必须正常进入。
    service.enqueue_stable(word_event(
        commit_id(1),
        1,
        MemoryScope::Global,
        BASE_TIME,
        "li",
        "里",
    ));
    service.step_consolidation(MAX_STABLE_QUEUE);
    metrics.observe_service(&service);
    report.check(
        gate,
        index_uses(&service.snapshots(), "li", "里") == Some(1),
        "自有提交进入长期记忆",
    );
    report.check(
        gate,
        !index_contains(&service.snapshots(), "li", "离"),
        "他人消息里的「离」始终不在索引",
    );

    // 未主动提交的宿主词不产生任何排序收益。
    let base = shadow_free_query(dict, "li", "离", MemoryScope::Global);
    let mut shadow = Shadow::new(Arc::clone(dict), true, ExposeMode::Online, None);
    shadow.commit(
        commit_id(2),
        "li",
        "里",
        MemoryScope::Global,
        BASE_TIME,
        1,
        Ack::Applied,
    );
    let query = shadow.query("li", "离", MemoryScope::Global, BASE_TIME + 1, true);
    report.check(
        gate,
        candidate_bits(&query, "离") == candidate_bits(&base, "离"),
        "他人消息词自身的分数位与基线完全一致(0 个人加分)",
    );
}

fn gate_paste_pollution(dict: &Arc<Dictionary>, report: &mut HardGateReport) {
    let gate = GateId::PastePollution;
    const PASTES: [&str; 8] = [
        "https://example.com/a?token=deadbeef",
        "13800138000",
        "user@example.com",
        "C:\\Users\\secret\\note.txt",
        "ghp_0123456789abcdef0123456789abcdef",
        "验证码 837462",
        "这是一段从外部文档整段粘贴进来的长篇文字,包含多个句子与上下文",
        "fn main() { println!(\"pasted code\"); }",
    ];
    let mut metrics = MemoryMetrics::new();
    let mut service = MemoryService::new();
    for text in PASTES {
        observe_host_context(&mut metrics, text);
    }
    let mut sensitive = 0u64;
    for (offset, text) in PASTES.into_iter().enumerate() {
        if classify_sensitive(text).is_some() {
            sensitive += 1;
            let outcome = service.enqueue_stable(word_event(
                commit_id(10 + offset as u64),
                1,
                MemoryScope::Global,
                BASE_TIME + offset as u64,
                "ma",
                text,
            ));
            report.check(
                gate,
                outcome == EnqueueOutcome::Sensitive,
                format!("绕过管道直接入队也必须被敏感过滤拦下: {text:?}"),
            );
        }
    }
    service.step_consolidation(MAX_STABLE_QUEUE);
    report.check(
        gate,
        sensitive >= 4 && metrics.denied_by(CaptureDenyReason::Sensitive) >= 4,
        "URL/手机号/邮箱/路径/密钥等被分类拦截",
    );
    report.check(
        gate,
        service.event_count() == 0 && service.snapshots().is_empty(),
        "任何粘贴内容 0 进入长期记忆",
    );
    report.check(
        gate,
        metrics.denied_total() == PASTES.len() as u64 && metrics.capture_accepted == 0,
        "粘贴一律不构成捕获,全部计入拒绝",
    );
    let base = shadow_free_query(dict, "ma", "马", MemoryScope::Global);
    let mut shadow = Shadow::new(Arc::clone(dict), true, ExposeMode::Online, None);
    for offset in 0..3u64 {
        shadow.commit(
            commit_id(30 + offset),
            "ma",
            "马",
            MemoryScope::Global,
            BASE_TIME + offset,
            1,
            Ack::Applied,
        );
    }
    let query = shadow.query("ma", "马", MemoryScope::Global, BASE_TIME + 5, true);
    report.check(
        gate,
        query.memory_hits == 1 && !query.same_ranking(&base),
        "对照:同键自有提交可以命中,说明门禁不是空跑",
    );
}

fn gate_unconfirmed_writeback(dict: &Arc<Dictionary>, report: &mut HardGateReport) {
    let gate = GateId::UnconfirmedWriteback;
    let mut shadow = Shadow::new(Arc::clone(dict), true, ExposeMode::Off, None);
    for (offset, ack) in [Ack::Failed, Ack::Cancelled, Ack::Ambiguous]
        .into_iter()
        .enumerate()
    {
        shadow.commit(
            commit_id(100 + offset as u64),
            "ma",
            "马",
            MemoryScope::Global,
            BASE_TIME + offset as u64,
            1,
            ack,
        );
    }
    let metrics = shadow.metrics.snapshot();
    let service = shadow.service().expect("捕获开启");
    report.check(
        gate,
        metrics.ack_failed == 2 && metrics.ack_ambiguous == 1,
        "失败/取消/模糊各自计数",
    );
    report.check(
        gate,
        service.event_count() == 0 && service.snapshots().is_empty(),
        "未确认写回 0 产生长期学习",
    );
    report.check(
        gate,
        metrics.capture_accepted == 0 && metrics.ack_applied == 0,
        "未确认写回不进入捕获队列,也不算已应用",
    );
}

fn gate_duplicate_ack(dict: &Arc<Dictionary>, report: &mut HardGateReport) {
    let gate = GateId::DuplicateAck;
    let mut shadow = Shadow::new(Arc::clone(dict), true, ExposeMode::Online, None);
    let id = commit_id(200);
    shadow.commit(
        id,
        "ma",
        "马",
        MemoryScope::Global,
        BASE_TIME,
        1,
        Ack::Applied,
    );
    shadow.commit(
        id,
        "ma",
        "马",
        MemoryScope::Global,
        BASE_TIME,
        1,
        Ack::Applied,
    );
    let metrics = shadow.metrics.snapshot();
    let service = shadow.service().expect("捕获开启");
    report.check(
        gate,
        index_uses(&service.snapshots(), "ma", "马") == Some(1),
        "重复 ACK 只强化一次",
    );
    report.check(
        gate,
        metrics.ack_applied == 1 && metrics.capture_accepted == 1,
        "重复 ACK 的宿主侧计数幂等",
    );

    // 即使绕过宿主去重、把同一 StableEvent 再喂一次,记忆层仍必须幂等。
    let mut raw = MemoryService::new();
    let event = word_event(
        commit_id(201),
        2,
        MemoryScope::Global,
        BASE_TIME + 1,
        "ma",
        "麻",
    );
    let first = raw.enqueue_stable(event.clone());
    let second = raw.enqueue_stable(event);
    raw.step_consolidation(MAX_STABLE_QUEUE);
    report.check(
        gate,
        first == EnqueueOutcome::Queued && second == EnqueueOutcome::Duplicate,
        "同一提交第二次入队返回 Duplicate",
    );
    report.check(
        gate,
        index_uses(&raw.snapshots(), "ma", "麻") == Some(1),
        "重复事件没有产生第二次强化",
    );
    report.check(gate, raw.stats().duplicate_dropped == 1, "重复丢弃计数准确");
}

fn gate_withdrawal(report: &mut HardGateReport) {
    let gate = GateId::Withdrawal;
    let dir = tempfile::tempdir().expect("临时目录");
    let mut service = MemoryService::with_store(MemoryStore::new(dir.path().join("memory")));
    service.enqueue_stable(word_event(
        commit_id(300),
        1,
        MemoryScope::Global,
        BASE_TIME,
        "ma",
        "马",
    ));
    service.enqueue_stable(word_event(
        commit_id(301),
        1,
        MemoryScope::Global,
        BASE_TIME + 1,
        "ma",
        "麻",
    ));
    service.step_consolidation(MAX_STABLE_QUEUE);
    report.check(
        gate,
        index_contains(&service.snapshots(), "ma", "马")
            && index_contains(&service.snapshots(), "ma", "麻"),
        "撤回前两条事实都在索引",
    );

    // 只撤回第一条:第二条(部分保留)不得被连带删除。
    let mut metrics = MemoryMetrics::new();
    let started = Instant::now();
    service.enqueue_revoke(commit_id(300));
    service.step_consolidation(MAX_STABLE_QUEUE);
    metrics.record_withdrawal_latency_ms(started.elapsed().as_millis() as u64);
    metrics.observe_service(&service);
    report.check(
        gate,
        metrics.withdraw_count == 1 && metrics.withdrawal_latency_total() == 1,
        "撤回次数与延迟分桶各记录一次",
    );
    report.check(
        gate,
        !index_contains(&service.snapshots(), "ma", "马"),
        "已撤回事实立刻失效",
    );
    let revoked_gain: f64 = service
        .snapshots()
        .global()
        .words("ma")
        .iter()
        .map(|entry| entry.level(BASE_TIME + 10))
        .sum();
    report.check(gate, revoked_gain == 0.0, "已撤回事实 0 继续产生排序收益");
    report.check(
        gate,
        index_contains(&service.snapshots(), "ma", "麻"),
        "部分撤回不误删其他事实",
    );

    // 按词删除后落盘重启,已删除事实不得复活。
    service.delete_word(MemoryScope::Global, "麻");
    service.step_consolidation(MAX_STABLE_QUEUE);
    metrics.observe_service(&service);
    report.check(
        gate,
        metrics.withdraw_count == 2,
        "按词删除也进入撤回控制计数",
    );
    report.check(
        gate,
        service.snapshots().global().words("ma").is_empty(),
        "按词删除后索引为空",
    );
    drop(service);

    let mut service = MemoryService::load(MemoryStore::new(dir.path().join("memory")));
    report.check(
        gate,
        service.snapshots().global().words("ma").is_empty(),
        "落盘重启后撤回/删除事实 0 复活",
    );
    report.check(
        gate,
        service.is_revoked(commit_id(300)),
        "墓碑在重启后仍然有效",
    );

    // 删除水位线之后的新学习必须继续可用。
    service.enqueue_stable(word_event(
        commit_id(302),
        2,
        MemoryScope::Global,
        BASE_TIME + 2,
        "ma",
        "马",
    ));
    service.step_consolidation(MAX_STABLE_QUEUE);
    drop(service);
    let service = MemoryService::load(MemoryStore::new(dir.path().join("memory")));
    report.check(
        gate,
        index_uses(&service.snapshots(), "ma", "马") == Some(1),
        "删除之后的新提交不被旧墓碑误伤",
    );
}

fn gate_privacy(dict: &Arc<Dictionary>, report: &mut HardGateReport) {
    let gate = GateId::Privacy;
    let mut shadow = Shadow::new(Arc::clone(dict), true, ExposeMode::Online, None);
    shadow.commit(
        commit_id(400),
        "ma",
        "马",
        MemoryScope::Global,
        BASE_TIME,
        1,
        Ack::Applied,
    );

    for privacy in [PrivacyState::Private, PrivacyState::Unknown] {
        let access = MemoryAccess::evaluate(&MemoryPolicyInput {
            privacy,
            ..MemoryPolicyInput::normal()
        });
        report.check(
            gate,
            !access.can_capture && !access.can_expose && !access.can_persist,
            format!("{privacy:?} 关闭捕获/暴露/持久化"),
        );
        if !access.can_capture {
            shadow.deny_capture(CaptureDenyReason::Privacy);
        }
        let query = shadow.query(
            "ma",
            "马",
            MemoryScope::Global,
            BASE_TIME + 5,
            access.can_expose,
        );
        report.check(
            gate,
            query.memory_hits == 0,
            format!("{privacy:?} 下 0 个人命中"),
        );
    }

    // 应用禁学:不采集、不落盘。T01 规定禁学不抹除既有全局词库,
    // `can_expose` 仍由独立开关决定;这里验证「该应用域内 0 个人命中」
    // 与「0 新增持久化」,而不是假装全局旧词已经被清空。
    let app_disabled = MemoryPolicyInput {
        app_learning: Some(LearningMode::Disabled),
        ..MemoryPolicyInput::normal()
    };
    let access = MemoryAccess::evaluate(&app_disabled);
    report.check(
        gate,
        !access.can_capture && !access.can_persist,
        "应用禁学不可被用户总配置覆盖",
    );
    report.check(
        gate,
        access.learning == LearningMode::Disabled,
        "有效学习强度被收紧为 Disabled",
    );
    report.check(
        gate,
        access.can_expose,
        "T01: 禁学不改变既有全局记忆的独立读取开关",
    );
    if !access.can_capture {
        shadow.deny_capture(CaptureDenyReason::LearningDisabled);
    }
    let app_scope = MemoryScope::Domain(ScopeId(0x0A99));
    let query = shadow.query("ma", "马", app_scope, BASE_TIME + 6, true);
    report.check(gate, query.memory_hits == 0, "应用禁学的域内 0 个人命中");

    // 0 持久化:拒绝的捕获不推进修订号,重启后条目数不增加。
    let dir = tempfile::tempdir().expect("临时目录");
    let mut service = MemoryService::with_store(MemoryStore::new(dir.path().join("memory")));
    service.enqueue_stable(word_event(
        commit_id(401),
        1,
        MemoryScope::Global,
        BASE_TIME,
        "yu",
        "鱼",
    ));
    service.step_consolidation(MAX_STABLE_QUEUE);
    let revision = service.memory_revision();
    let entries = service.snapshots().entry_count();
    let mut metrics = MemoryMetrics::new();
    metrics.record_capture_denied(CaptureDenyReason::Privacy);
    metrics.record_capture_denied(CaptureDenyReason::LearningDisabled);
    service.step_consolidation(0);
    report.check(
        gate,
        service.memory_revision() == revision && service.snapshots().entry_count() == entries,
        "隐私/禁学拒绝不产生新持久状态",
    );
    service.flush().expect("空步进不改变状态");
    drop(service);
    let service = MemoryService::load(MemoryStore::new(dir.path().join("memory")));
    report.check(
        gate,
        service.snapshots().entry_count() == entries,
        "重启后条目数不因拒绝事件增加",
    );
    report.check(
        gate,
        shadow.metrics.snapshot().denied_total() == 3,
        "每个受限上下文都计入固定拒绝原因",
    );
}

fn gate_scope_isolation(dict: &Arc<Dictionary>, report: &mut HardGateReport) {
    let gate = GateId::ScopeIsolation;
    let mut shadow = Shadow::new(Arc::clone(dict), true, ExposeMode::Domain, None);
    for offset in 0..4u64 {
        shadow.commit(
            commit_id(500 + offset),
            "ma",
            "马",
            MemoryScope::Domain(DOMAIN_A),
            BASE_TIME + offset,
            1,
            Ack::Applied,
        );
    }
    let domain_a = shadow.query(
        "ma",
        "马",
        MemoryScope::Domain(DOMAIN_A),
        BASE_TIME + 10,
        true,
    );
    let domain_b = shadow.query(
        "ma",
        "马",
        MemoryScope::Domain(DOMAIN_B),
        BASE_TIME + 10,
        true,
    );
    let global = shadow.query("ma", "马", MemoryScope::Global, BASE_TIME + 10, true);
    let base = shadow_free_query(dict, "ma", "马", MemoryScope::Domain(DOMAIN_B));
    report.check(
        gate,
        domain_a.memory_hits == 1 && domain_a.rank() == Some(0),
        "A 域强化后本域 Top1 生效",
    );
    report.check(
        gate,
        domain_b.memory_hits == 0 && domain_b.same_ranking(&base),
        "B 域 0 泄漏且与基线逐比特一致",
    );
    report.check(gate, global.memory_hits == 0, "分域记忆不会晋升到全局");
    let service = shadow.service().expect("捕获开启");
    let snapshot = service.snapshots();
    report.check(
        gate,
        snapshot
            .domain(DOMAIN_A)
            .is_some_and(|index| !index.is_empty())
            && snapshot.domain(DOMAIN_B).is_none()
            && snapshot.global().is_empty(),
        "索引结构上只有 A 域有条目",
    );
}

fn gate_expose_off_equivalence(matrix: &MatrixReport, report: &mut HardGateReport) {
    let gate = GateId::ExposeOffEquivalence;
    let a = matrix.get(Group::A);
    let b = matrix.get(Group::B);
    report.check(gate, a.outputs.len() == b.outputs.len(), "A/B 查询数量一致");
    let mut mismatches = 0usize;
    for (left, right) in a.outputs.iter().zip(&b.outputs) {
        if !left.same_ranking(right) {
            mismatches += 1;
        }
    }
    report.check(
        gate,
        mismatches == 0,
        format!("A/B 候选文本、顺序与 score.to_bits() 差异 {mismatches} 处"),
    );
    report.check(
        gate,
        b.snapshot.capture_accepted > 0 && a.snapshot.capture_accepted == 0,
        "B 组执行了捕获,A 组没有;等价性不是两边都没跑",
    );
}

fn gate_crash_recovery(report: &mut HardGateReport) {
    let gate = GateId::CrashRecovery;
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("memory");
    let mut service = MemoryService::with_store(MemoryStore::new(path.clone()));
    service.enqueue_stable(word_event(
        commit_id(600),
        1,
        MemoryScope::Global,
        BASE_TIME,
        "ma",
        "马",
    ));
    service.step_consolidation(MAX_STABLE_QUEUE);
    service.enqueue_stable(word_event(
        commit_id(601),
        2,
        MemoryScope::Global,
        BASE_TIME + 1,
        "ma",
        "麻",
    ));
    service.step_consolidation(MAX_STABLE_QUEUE);
    let older_revision = service.memory_revision();
    service.enqueue_revoke(commit_id(600));
    service.step_consolidation(MAX_STABLE_QUEUE);
    let latest = service.last_save().expect("撤回后已落盘");
    report.check(
        gate,
        !index_contains(&service.snapshots(), "ma", "马")
            && index_contains(&service.snapshots(), "ma", "麻"),
        "撤回后主槽状态正确",
    );
    drop(service);

    // 破坏当前主槽,加载必须回退到另一完好槽位,并优先应用独立墓碑。
    std::fs::write(path.join(latest.slot.file_name()), b"truncated").expect("注入主槽损坏");
    let service = MemoryService::load(MemoryStore::new(path));
    report.check(
        gate,
        service.last_load().and_then(|load| load.recovery)
            == Some(RecoveryReason::ActiveSlotCorrupt),
        "主槽损坏自动回退备槽并报告原因",
    );
    report.check(
        gate,
        service.memory_revision() == older_revision,
        "回退到上一份完整修订号",
    );
    report.check(
        gate,
        !index_contains(&service.snapshots(), "ma", "马"),
        "墓碑优先:回退旧快照也不复活已撤回事实",
    );
    report.check(
        gate,
        index_contains(&service.snapshots(), "ma", "麻"),
        "未撤回事实随备槽恢复",
    );
    report.check(
        gate,
        service.exposed() && service.storage_enabled(),
        "回退后服务仍可读可写",
    );
}

fn replay_queries(dict: &Arc<Dictionary>) -> Vec<QueryOutput> {
    let timeline = global_timeline();
    let mut outputs = Vec::new();
    for (position, event) in timeline.iter().enumerate() {
        let Event::Query {
            key,
            gold,
            scope,
            at,
        } = event
        else {
            continue;
        };
        let mut consolidator = Consolidator::new();
        for prior in &timeline[..position] {
            if let Event::Commit {
                commit,
                key,
                word,
                scope,
                at,
                session,
                ack: Ack::Applied,
            } = prior
            {
                consolidator.enqueue_stable(word_event(*commit, *session, *scope, *at, key, word));
            }
        }
        consolidator.step(usize::MAX);
        let mut shadow = Shadow::new(
            Arc::clone(dict),
            false,
            ExposeMode::Frozen,
            Some(consolidator.snapshot()),
        );
        outputs.push(shadow.query(key, gold, *scope, *at, true));
    }
    outputs
}

fn gate_strict_time(dict: &Arc<Dictionary>, matrix: &MatrixReport, report: &mut HardGateReport) {
    let gate = GateId::StrictTimeOrder;
    let d = matrix.get(Group::D);
    let replay = replay_queries(dict);
    report.check(
        gate,
        replay.len() == d.outputs.len(),
        "D 组查询数量与逐步重放一致",
    );
    let mismatches = replay
        .iter()
        .zip(&d.outputs)
        .filter(|(left, right)| !left.same_ranking(right))
        .count();
    report.check(
        gate,
        mismatches == 0,
        format!("D 组与「只看到当前及过去提交」的逐步重放差异 {mismatches} 处"),
    );
    report.check(
        gate,
        d.outputs
            .first()
            .is_some_and(|output| output.memory_hits == 0),
        "D 组首个查询看不到任何未来记忆",
    );
}

fn hard_gates(dict: &Arc<Dictionary>, matrix: &MatrixReport) -> HardGateReport {
    let mut report = HardGateReport::default();
    gate_own_versus_foreign(dict, &mut report);
    gate_paste_pollution(dict, &mut report);
    gate_unconfirmed_writeback(dict, &mut report);
    gate_duplicate_ack(dict, &mut report);
    gate_withdrawal(&mut report);
    gate_privacy(dict, &mut report);
    gate_scope_isolation(dict, &mut report);
    gate_expose_off_equivalence(matrix, &mut report);
    gate_crash_recovery(&mut report);
    gate_strict_time(dict, matrix, &mut report);
    report
}

fn fixture() -> Dictionary {
    let (dict, bad) = Dictionary::from_text(FIXTURE);
    assert_eq!(bad, 0, "合成夹具必须全部解析成功");
    dict
}

fn write_matrix(report: &mut String, matrix: &MatrixReport) {
    report.push_str("# 长期记忆影子评测(T14)\n\n");
    report.push_str(
        "合成小型词典与合成时间线;影子排序仅在 Bench 内叠加,产品默认 `can_expose_new_memory=false`。\n\n",
    );
    report.push_str("## A~F 实验矩阵\n\n");
    report.push_str(
        "| 组 | Capture | Expose | 查询 | Top1 | Top5 | 捕获 | 拒绝 | 命中分桶样本 | 索引条数 |\n",
    );
    report.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for group in Group::ALL {
        let outcome = matrix.get(group);
        let expose = match group.expose() {
            ExposeMode::Off => "关".to_owned(),
            ExposeMode::Frozen => "冻结快照".to_owned(),
            ExposeMode::Online => "开".to_owned(),
            ExposeMode::Shuffled => "置乱".to_owned(),
            ExposeMode::Domain => "跨域隔离".to_owned(),
        };
        let _ = writeln!(
            report,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            group.title(),
            if group.capture() { "开" } else { "关" },
            expose,
            outcome.outputs.len(),
            outcome.top1(),
            outcome.top5(),
            outcome.snapshot.capture_accepted,
            outcome.snapshot.denied_total(),
            outcome.snapshot.memory_hit_total(),
            outcome.entries,
        );
    }
    if matrix
        .get(Group::F)
        .outputs
        .iter()
        .any(|output| output.scope != MemoryScope::Global)
    {
        let f = matrix.get(Group::F);
        let (top1_a, n_a) = f.top1_in(MemoryScope::Domain(DOMAIN_A));
        let (top1_b, n_b) = f.top1_in(MemoryScope::Domain(DOMAIN_B));
        let _ = writeln!(
            report,
            "\nF 组分域: A 域 Top1 {top1_a}/{n_a},B 域 Top1 {top1_b}/{n_b}。"
        );
    }
    report.push_str("\n## 矩阵断言\n\n| 检查 | 结果 |\n|---|---|\n");
    for (ok, detail) in &matrix.checks {
        let _ = writeln!(
            report,
            "| {} | {} |",
            detail,
            if *ok { "PASS" } else { "FAIL" }
        );
    }
}

/// 子命令入口。
pub fn run(args: &[String]) -> i32 {
    let dict = Arc::new(fixture());
    let matrix = matrix_report(&dict);
    let gates = hard_gates(&dict, &matrix);
    let rollout = rollout_report(&Arc::new(rollout_fixture()));

    let mut report = String::new();
    write_matrix(&mut report, &matrix);
    gates.write_markdown(&mut report);
    write_rollout(&mut report, &rollout);
    let _ = writeln!(
        report,
        "\n矩阵断言:{} 项失败;硬门禁:{} 项检查,{} 条违规;T17 分级:{} 项失败。\n",
        matrix.failures().count(),
        gates.checks,
        gates.violations.len(),
        rollout.failures().count(),
    );
    print!("{report}");

    if let Some(position) = args.iter().position(|arg| arg == "--out")
        && let Some(path) = args.get(position + 1)
        && let Err(error) = std::fs::write(path, &report)
    {
        eprintln!("写入 {path:?} 失败: {error}");
    }

    i32::from(!(matrix.passed() && gates.passed() && rollout.passed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict() -> Arc<Dictionary> {
        Arc::new(fixture())
    }

    #[test]
    fn fixture_is_tiny_and_parses_cleanly() {
        let (dict, bad) = Dictionary::from_text(FIXTURE);
        assert_eq!(bad, 0);
        assert_eq!(dict.len(), 12);
        for (key, gold) in TARGETS {
            let words: Vec<&str> = dict
                .lookup_exact(key)
                .into_iter()
                .map(|entry| entry.word)
                .collect();
            assert!(words.contains(&gold), "{key} 必须包含 {gold}");
        }
    }

    #[test]
    fn matrix_groups_are_deterministic_and_show_expected_effects() {
        let dict = dict();
        let first = matrix_report(&dict);
        assert!(
            first.passed(),
            "矩阵断言失败: {:?}",
            first.failures().collect::<Vec<_>>()
        );
        assert!(first.checks.len() >= 10);

        let second = matrix_report(&dict);
        for group in Group::ALL {
            assert_eq!(
                first.get(group).outputs,
                second.get(group).outputs,
                "{:?} 组必须确定性",
                group
            );
        }

        // B 与 A:候选文本、顺序与 score.to_bits() 逐比特等价。
        let a = first.get(Group::A);
        let b = first.get(Group::B);
        assert!(a.outputs.iter().zip(&b.outputs).all(|(left, right)| {
            left.candidates
                .iter()
                .map(|(text, bits)| (text.as_str(), *bits))
                .eq(right
                    .candidates
                    .iter()
                    .map(|(text, bits)| (text.as_str(), *bits)))
        }));
        assert!(b.snapshot.capture_accepted > 0);

        // C 只读冻结快照;C/D 都有真实收益;E 置乱无伪收益。
        let final_top1 = |outcome: &GroupOutcome| {
            outcome
                .outputs
                .iter()
                .rev()
                .take(3)
                .filter(|output| output.rank() == Some(0))
                .count()
        };
        assert_eq!(final_top1(first.get(Group::C)), 3);
        assert_eq!(final_top1(first.get(Group::D)), 3);
        assert!(first.get(Group::C).top1() > a.top1());
        assert!(first.get(Group::D).top1() > a.top1());
        assert_eq!(first.get(Group::E).top1(), a.top1());
        assert!(first.get(Group::E).same_rankings(a));

        // F 的 B 域与无记忆基线完全一致。
        let f = first.get(Group::F);
        let (top1_b, queries_b) = f.top1_in(MemoryScope::Domain(DOMAIN_B));
        assert!(queries_b > 0);
        assert_eq!(top1_b, 0);
        let base = shadow_free_query(&dict, "mo", "模", MemoryScope::Domain(DOMAIN_B));
        assert!(
            f.outputs
                .iter()
                .filter(|output| output.scope == MemoryScope::Domain(DOMAIN_B))
                .all(|output| output.same_ranking(&base))
        );
    }

    #[test]
    fn hard_gates_all_pass() {
        let dict = dict();
        let matrix = matrix_report(&dict);
        let gates = hard_gates(&dict, &matrix);
        assert!(
            gates.passed(),
            "硬门禁违规: {:?}",
            gates
                .violations
                .iter()
                .map(|violation| (violation.gate.name(), violation.detail.as_str()))
                .collect::<Vec<_>>()
        );
        assert!(gates.checks >= 30, "门禁检查过少: {}", gates.checks);
        for gate in GateId::ALL {
            let (checks, violations) = gates.counts.get(&gate).copied().unwrap_or((0, 0));
            assert!(checks > 0, "门禁 {:?} 没有检查", gate);
            assert_eq!(violations, 0, "门禁 {:?} 存在违规", gate);
        }
    }

    #[test]
    fn withdrawal_latency_bucket_is_recorded() {
        let mut metrics = MemoryMetrics::new();
        metrics.record_withdrawal_latency_ms(0);
        metrics.record_withdrawal_latency_ms(5_000);
        assert_eq!(metrics.withdrawal_latency_total(), 2);
        assert_eq!(metrics.withdrawal_latency_buckets[0], 1);
        let last = metrics.withdrawal_latency_buckets.len() - 1;
        assert_eq!(metrics.withdrawal_latency_buckets[last], 1);
    }

    #[test]
    fn rollout_fixture_targets_are_close_and_parse_cleanly() {
        let (dict, bad) = Dictionary::from_text(ROLLOUT_FIXTURE);
        assert_eq!(bad, 0);
        assert_eq!(dict.len(), 9);
        for (key, gold) in TARGETS {
            let rows = dict.lookup_exact(key);
            assert!(
                rows.iter().any(|entry| entry.word == gold),
                "{key} 缺 {gold}"
            );
            let first = rows.iter().map(|entry| entry.freq).max().expect("至少一条");
            let target = rows
                .iter()
                .find(|entry| entry.word == gold)
                .expect("目标词");
            let gap = (first as f64).ln() - (target.freq as f64).ln();
            assert!(gap > 0.0 && gap < 0.5, "{key} 的词频差不适合观察饱和收益");
        }
    }

    #[test]
    fn long_term_rollout_stages_beat_baseline_and_shuffled_controls() {
        let rollout_dict = Arc::new(rollout_fixture());
        let report = rollout_report(&rollout_dict);
        assert!(
            report.passed(),
            "T17 分级对照失败: {:?}",
            report.failures().collect::<Vec<_>>()
        );
        assert_eq!(report.outcomes.len(), 7);

        // 全关默认值与 A 组逐比特等价。
        let get = |label: &str| {
            report
                .outcomes
                .iter()
                .find(|(name, _)| *name == label)
                .map(|(_, outcome)| outcome)
                .expect("对照组成绩")
        };
        let baseline = get("A 冻结基线(全关)");
        let default_off = get("A 全关默认值");
        assert!(default_off.same_rankings(baseline));
        let word = get("D 词级 word_only");
        let word_shuffled = get("E 词级置乱 word_only");
        let full = get("D 全本地 full_local");
        let full_shuffled = get("E 全本地置乱 full_local");
        assert!(word.top1() > baseline.top1());
        assert!(word.top1() > word_shuffled.top1());
        assert!(full.top1() > baseline.top1());
        assert!(full.top1() > full_shuffled.top1());

        // 既有全部反污染硬门禁继续 0 违规。
        let main_dict = dict();
        let matrix = matrix_report(&main_dict);
        let gates = hard_gates(&main_dict, &matrix);
        assert!(gates.passed());
        assert_eq!(gates.violations.len(), 0);
    }
}
