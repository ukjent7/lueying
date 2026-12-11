//! 候选剪枝(单阶段接线的删除半边)的护栏:随机属性 + 有界穷举。
//!
//! 剪枝是重排的逆操作。模型只该决定「哪条不可能」,不该动用户和引擎已经定下的
//! 东西,所以「能删什么」必须是引擎本地的断言,不能依赖打分器今天恰好过滤了哪些
//! 特征 —— 打分器改一版特征,输入法不该因此开始删用户置顶的词。
//!
//! 钉住的性质:
//!
//!   * 幸存者保持原相对顺序,删掉的恰好是点名的那几条,不多不少;
//!   * 首位永不删,剪枝后按空格上屏的仍与剪枝前同一条;
//!   * 形状错误的批次一条都不动,保护项只被跳过、不连累同批(候选、高亮、页号、版本号全不变);
//!   * 成功时版本号恰好加一 —— 异步结果靠它判断过期;
//!   * 内联预览的分段跟着新首位走,不会把上一条的切分留在屏幕上。

use std::sync::Arc;

use lueying_dict::Dictionary;

use crate::{Candidate, Config, Engine, Event, Key};

/// 自带的线性同余发生器:属性测试不值得为几颗随机数引依赖,也不能让
/// 失败用例随机器时间漂移。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// 直接摆一串候选,把「能不能删」从词典内容里解耦出来。
fn synthetic(count: usize) -> Engine {
    let (dict, bad) = Dictionary::from_text("你\t9000\tni\n");
    assert_eq!(bad, 0);
    let mut engine = Engine::new(Arc::new(dict), Config::default());
    engine.cands = (0..count)
        .map(|i| Candidate::whole(4, format!("词{i}"), 1000.0 - i as f64))
        .collect();
    engine
}

/// 真词典下的一次组合:用来验证护栏与真实候选标记对得上。
fn real_engine() -> Engine {
    let (dict, bad) = Dictionary::from_text(
        "你\t9000\tni\n拟\t600\tni\n好\t9000\thao\n你好\t5000\tni'hao\n拟好\t800\tni'hao\n",
    );
    assert_eq!(bad, 0);
    Engine::new(Arc::new(dict), Config::default())
}

fn type_into(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        assert!(engine.process(Key::Letter(ch)).is_empty());
    }
}

/// 剪枝只该改候选集合;这些状态一起变说明动到了别处。
fn snapshot(engine: &Engine) -> (Vec<String>, usize, usize, u64) {
    (
        engine.candidates(),
        engine.highlight(),
        engine.page(),
        engine.revision(),
    )
}

fn without(texts: &[String], removed: &[usize]) -> Vec<String> {
    texts
        .iter()
        .enumerate()
        .filter(|(at, _)| !removed.contains(at))
        .map(|(_, text)| text.clone())
        .collect()
}

#[test]
fn unified_pruning_uses_the_reordered_positions_and_protects_fixed_items() {
    let mut engine = synthetic(5);
    engine.cands[1].no_learn = true;

    assert!(engine.apply_unified_decision(&[4, 0, 2], &[2, 1, 4], None));

    assert_eq!(engine.candidates(), ["词4", "词1", "词0", "词3"]);
}

/// 随机子集:删掉的恰好是点名的那些,幸存者保持原顺序,版本号加一。
#[test]
fn survivors_keep_their_relative_order() {
    let mut rng = Rng(0x5eed_0001);
    for trial in 0..300 {
        let count = 2 + rng.below(7);
        let mut engine = synthetic(count);
        let before = engine.candidates();
        let before_rev = engine.revision();
        let mut removed: Vec<usize> = (1..count).filter(|_| rng.below(2) == 0).collect();
        if removed.is_empty() {
            removed.push(1 + rng.below(count - 1));
        }
        assert_eq!(
            engine.remove_candidates(before_rev, &removed),
            removed.len(),
            "第 {trial} 轮:合法的剪枝集合 {removed:?} 被拒"
        );
        assert_eq!(
            engine.candidates(),
            without(&before, &removed),
            "第 {trial} 轮:删 {removed:?} 之后顺序或内容不对(原来 {before:?})"
        );
        assert_eq!(engine.highlight(), 0, "剪枝后高亮应落在新首位");
        assert_eq!(engine.page(), 0, "剪枝后应回到第一页");
        assert_eq!(engine.revision(), before_rev + 1, "成功只该加一个版本号");
    }
}

/// 引擎自己的保护项:同批里再跟一条普通候选,保护项留下、另一条照删。
///
/// 逐条过滤而不是整批否决,是因为模型最没把握的往往正是快捷项;让它一个人
/// 拖垮整批,等于在最该剪的地方永远剪不动。
#[test]
fn protected_candidates_survive_while_their_siblings_go() {
    let mut rng = Rng(0x5eed_0002);
    for trial in 0..300 {
        let count = 3 + rng.below(6);
        let mut engine = synthetic(count);
        let guarded = 1 + rng.below(count - 1);
        let sibling = (1..count).find(|&index| index != guarded).unwrap();
        let guarded_text = engine.candidates()[guarded].clone();
        let sibling_text = engine.candidates()[sibling].clone();
        let before_len = engine.candidates().len();
        let before_rev = engine.revision();
        let kind = match rng.below(8) {
            0 => {
                engine.cands[guarded].pinned = true;
                "置顶"
            }
            1 => {
                engine.cands[guarded].attested_context = true;
                "接上文"
            }
            2 => {
                let cand = &mut engine.cands[guarded];
                cand.learned = true;
                cand.level = crate::user::PROMOTE_LEVEL;
                "记牢"
            }
            3 => {
                engine.cands[guarded].quick = true;
                "快捷项"
            }
            4 => {
                engine.cands[guarded].no_learn = true;
                "不学习的固定项"
            }
            5 => {
                engine.cands[guarded].trusted = true;
                "可信命中"
            }
            6 => {
                engine.cands[guarded].personal = 1.0;
                "学过"
            }
            _ => {
                engine.cands[guarded].full = false;
                "非整串"
            }
        };
        assert_eq!(
            engine.remove_candidates(before_rev, &[guarded, sibling]),
            1,
            "第 {trial} 轮:{kind} 该被跳过,同批的普通候选照删"
        );
        assert_eq!(engine.candidates().len(), before_len - 1);
        assert!(
            engine.candidates().contains(&guarded_text),
            "第 {trial} 轮:{kind} 候选被剪掉了"
        );
        assert!(
            !engine.candidates().contains(&sibling_text),
            "第 {trial} 轮:同批的普通候选没被剪"
        );
    }
}

/// 整批都是保护项:一条不删,版本号也不动。
#[test]
fn an_all_protected_batch_changes_nothing() {
    let mut engine = synthetic(4);
    engine.cands[1].pinned = true;
    engine.cands[2].quick = true;
    engine.cands[3].trusted = true;
    let before = snapshot(&engine);
    assert_eq!(engine.remove_candidates(engine.revision(), &[1, 2, 3]), 0);
    assert_eq!(snapshot(&engine), before);
}

/// 参数非法(含首位、重复、越界、空集)一律先拒后动。
#[test]
fn invalid_positions_are_refused_before_anything_moves() {
    let mut engine = synthetic(5);
    let before = snapshot(&engine);
    for bad in [
        vec![0],
        vec![1, 1],
        vec![5],
        vec![2, 9],
        vec![3, 3, 4],
        Vec::new(),
    ] {
        assert_eq!(
            engine.remove_candidates(engine.revision(), &bad),
            0,
            "{bad:?} 不该被接受"
        );
        assert_eq!(snapshot(&engine), before, "{bad:?} 被拒后候选被动过");
    }
}

/// 翻页或移动过高亮:屏幕上的序号与模型看到的不是一回事,整批作废。
#[test]
fn a_paged_or_highlighted_list_refuses_pruning() {
    for (page, hl) in [(1, 1), (0, 2), (2, 4), (0, 5)] {
        let mut engine = synthetic(6);
        engine.page = page;
        engine.hl = hl;
        let before = snapshot(&engine);
        assert_eq!(
            engine.remove_candidates(engine.revision(), &[1]),
            0,
            "page={page} hl={hl} 时不该剪"
        );
        assert_eq!(
            snapshot(&engine),
            before,
            "page={page} hl={hl} 被拒后被动过"
        );
    }
}

/// 四条候选的全部 16 个子集:接受与否、留下什么、版本号怎么走,逐一对表。
#[test]
fn every_subset_of_four_is_decided_exactly() {
    for mask in 0..16u32 {
        let mut engine = synthetic(4);
        let before = engine.candidates();
        let rev = engine.revision();
        let removed: Vec<usize> = (0..4).filter(|i| mask & (1 << i) != 0).collect();
        let count = engine.remove_candidates(rev, &removed);
        // 空集无事可做,含首位的集合是形状错误:两者都必须一条不动。
        let legal = !removed.is_empty() && !removed.contains(&0);
        assert_eq!(
            count,
            if legal { removed.len() } else { 0 },
            "子集 {mask:04b} 的判定不对"
        );
        if legal {
            assert_eq!(
                engine.candidates(),
                without(&before, &removed),
                "子集 {mask:04b}"
            );
            assert_eq!(engine.revision(), rev + 1, "子集 {mask:04b} 的版本号不对");
        } else {
            assert_eq!(engine.candidates(), before, "空集不该改候选");
            assert_eq!(engine.revision(), rev, "空集不该加版本号");
        }
    }
}

/// 真实候选上剪完,按空格上屏的必须还是同一条,内联切分也跟着新首位。
#[test]
fn pruning_never_changes_what_space_commits() {
    let mut engine = real_engine();
    type_into(&mut engine, "nihao");
    let leader = engine.candidates()[0].clone();
    let leader_spans = engine.candidates_detailed()[0].spans.clone();
    let removable: Vec<usize> = (1..engine.candidates().len())
        .filter(|&index| engine.prunable(index))
        .collect();
    assert!(!removable.is_empty(), "词典没给出可剪的整串候选,用例失效");
    let rev = engine.revision();
    assert_eq!(
        engine.remove_candidates(rev, &removable),
        removable.len(),
        "整串候选应当可剪"
    );
    assert_eq!(engine.candidates()[0], leader, "剪枝改了首位");
    assert_eq!(
        engine.composition().map(|comp| comp.seg_spans.clone()),
        Some(leader_spans),
        "内联预览还留着被剪那条的切分"
    );
    assert_eq!(engine.process(Key::Space), [Event::Commit(leader)]);
}

/// 版本号对不上:这批位置属于另一版候选,一条都不许删。
///
/// 这是异步决策最典型的竞态 —— 模型算的时候引擎已经换过候选集。
#[test]
fn a_stale_revision_prunes_nothing() {
    let mut engine = synthetic(5);
    let stale_rev = engine.revision();
    // 引擎自己往前推一格,调用方手里的版本号就过期了。
    assert!(engine.promote(1), "先把引擎往前推一格");
    assert_eq!(engine.revision(), stale_rev + 1);
    let before = snapshot(&engine);
    assert_eq!(
        engine.remove_candidates(stale_rev, &[2, 3]),
        0,
        "版本过期的剪枝必须整批作废"
    );
    assert_eq!(snapshot(&engine), before, "版本过期的剪枝动过候选");
    // 用当前版本号重来一次就成立。
    assert_eq!(engine.remove_candidates(engine.revision(), &[2, 3]), 2);
}

/// 保护名单只收「有人替它说过话」的候选:纠正候选、次级读法、语气词、刚误选过的
/// 都是同一串输入的另一种解释,正是模型该判断「哪条不可能」的对象,不该被保护。
#[test]
fn alternative_readings_stay_prunable() {
    for (flag, kind) in [
        ("rejected", "用户刚误选过"),
        ("correction", "手误纠正候选"),
        ("needs_clause_prefix", "只依附前文的语气词"),
        ("weaker_reading", "次级读法"),
    ] {
        let mut engine = synthetic(4);
        match flag {
            "rejected" => engine.cands[1].rejected = true,
            "correction" => engine.cands[1].correction = true,
            "needs_clause_prefix" => engine.cands[1].needs_clause_prefix = true,
            _ => engine.cands[1].weaker_reading = true,
        }
        let before_rev = engine.revision();
        assert_eq!(
            engine.remove_candidates(before_rev, &[1]),
            1,
            "{kind} 不在保护名单里,应当可剪"
        );
    }
}

/// 随机排列;保证不是升序,否则重排的护栏会整批拒掉。
fn permutation(rng: &mut Rng, count: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    for at in (1..count).rev() {
        let swap = rng.below(at + 1);
        order.swap(at, swap);
    }
    if order.is_sorted() {
        order.swap(0, 1);
    }
    order
}

/// 与离线重放的「先重排、再按映射位置摘」逐条对表:两条路径必须从同一个决策
/// 得到同一份候选表,否则 bench 上量到的收益在线上不成立。
///
/// 生成时排除 `order[0]`(决策自己的首位):真实决策从不剪掉重排后的第一名,
/// 离线重放会连首位一起摘,那不是同一个决策。
#[test]
fn prune_first_equals_the_offline_reorder_first() {
    let mut rng = Rng(0x5eed_0003);
    for trial in 0..200 {
        let count = 3 + rng.below(7);
        let order = permutation(&mut rng, count);
        let pruned: Vec<usize> = (1..count)
            .filter(|&index| index != order[0] && rng.below(3) == 0)
            .collect();
        let mut fast = synthetic(count);
        let mut slow = synthetic(count);
        let before = fast.candidates();

        let applied = fast.apply_decision(&order, &pruned);

        // 离线重放:先重排,再把原始位置换算成重排后的位置。
        assert!(slow.reorder_candidates_benchmark(&order), "第 {trial} 轮");
        let mut slots = order.clone();
        slots.sort_unstable();
        let mapped: Vec<usize> = pruned
            .iter()
            .map(|&index| {
                let at = order.iter().position(|&i| i == index).unwrap();
                slots[at]
            })
            .collect();
        if !mapped.is_empty() {
            assert!(slow.remove_candidates_benchmark(&mapped), "第 {trial} 轮");
        }

        assert_eq!(
            fast.candidates(),
            slow.candidates(),
            "第 {trial} 轮:先摘再排与先排再摘的结果不同"
        );
        assert_eq!(applied.removed, pruned.len(), "第 {trial} 轮摘除条数不对");
        assert_eq!(fast.candidates().len(), before.len() - pruned.len());
    }
}

/// 开了开局摘要窗口(候选一多,`arrange` 会二次整理前几名)也只摘该摘的:
/// 候选集合的差集对得上,首位是模型点的那一条。
#[test]
fn apply_decision_survives_the_opening_window_shuffle() {
    let mut rng = Rng(0x5eed_0004);
    for trial in 0..120 {
        let count = 4 + rng.below(5);
        let mut engine = synthetic(count);
        engine.sentence_summary_window = 1 + rng.below(3);
        let before = engine.candidates();
        let order = permutation(&mut rng, count);
        let top = before[order[0]].clone();
        let pruned: Vec<usize> = (1..count)
            .filter(|&index| index != order[0] && rng.below(2) == 0)
            .collect();

        engine.apply_decision(&order, &pruned);

        assert_eq!(
            engine.candidates()[0],
            top,
            "第 {trial} 轮首位不是模型点的那条"
        );
        let mut want: Vec<String> = before
            .iter()
            .enumerate()
            .filter(|(at, _)| !pruned.contains(at))
            .map(|(_, text)| text.clone())
            .collect();
        let mut got = engine.candidates();
        want.sort_unstable();
        got.sort_unstable();
        assert_eq!(got, want, "第 {trial} 轮摘错或摘多了");
    }
}

/// 不剪的时候,`apply_decision` 就是一次普通重排。
#[test]
fn apply_decision_without_pruning_is_just_the_reorder() {
    let mut fast = synthetic(5);
    let mut slow = synthetic(5);
    let applied = fast.apply_decision(&[2, 0, 1], &[]);
    assert_eq!(
        applied,
        crate::Applied {
            removed: 0,
            reordered: true
        }
    );
    assert!(slow.reorder_candidates(&[2, 0, 1]));
    assert_eq!(fast.candidates(), slow.candidates());
}

/// 剪枝被跳过(保护项)不能连累重排:顺序是模型的另一半结论。
#[test]
fn a_refused_prune_does_not_block_the_reorder() {
    let mut engine = synthetic(4);
    engine.cands[2].pinned = true;
    let applied = engine.apply_decision(&[3, 1], &[2]);
    assert_eq!(applied.removed, 0, "置顶项不该被摘");
    assert!(applied.reordered, "剪枝被跳过后重排仍应落地");
    assert_eq!(engine.candidates()[1], "词3");
    assert_eq!(engine.candidates().len(), 4);
}

/// 稀疏排列:只点名一部分槽位,其余候选原位不动。真实 reranker 常这样返回。
fn sparse_permutation(rng: &mut Rng, count: usize) -> Vec<usize> {
    let mut pool: Vec<usize> = (0..count).collect();
    let len = 2 + rng.below(count - 1);
    for at in 0..len {
        let swap = at + rng.below(count - at);
        pool.swap(at, swap);
    }
    let mut order = pool[..len].to_vec();
    if order.is_sorted() {
        order.swap(0, 1);
    }
    order
}

/// 稀疏 order 也必须与「先重排、再按身份摘」逐条相同。
///
/// 反例:`[A,B,C,D]`、order `[3,0,1]`、prune `[1]`。旧实现把 order 里的
/// 序号往前收成 `[2,0]`,得到 `[D,C,A]`;先重排再删 B 则是 `[D,A,C]`。
#[test]
fn sparse_order_matches_reorder_then_delete_by_identity() {
    let mut rng = Rng(0x5eed_0005);
    for trial in 0..400 {
        let count = 3 + rng.below(7);
        let order = sparse_permutation(&mut rng, count);
        let pruned: Vec<usize> = (1..count).filter(|_| rng.below(3) == 0).collect();
        if pruned.is_empty() {
            continue;
        }
        let mut fast = synthetic(count);
        let mut slow = synthetic(count);

        let applied = fast.apply_decision(&order, &pruned);

        // 离线对表:先重排,再按「候选原本的身份」换算到重排后的槽位删除。
        assert!(slow.reorder_candidates_benchmark(&order), "第 {trial} 轮");
        let mut sorted = order.clone();
        sorted.sort_unstable();
        let mapped: Vec<usize> = pruned
            .iter()
            .map(
                |index| match order.iter().position(|value| value == index) {
                    Some(at) => sorted[at],
                    None => *index,
                },
            )
            .collect();
        assert!(
            slow.remove_candidates_benchmark(&mapped),
            "第 {trial} 轮:{mapped:?}"
        );

        assert_eq!(
            fast.candidates(),
            slow.candidates(),
            "第 {trial} 轮:order={order:?} pruned={pruned:?}"
        );
        assert_eq!(applied.removed, pruned.len(), "第 {trial} 轮");
    }
}

/// 固定反例直接钉住目标结果,避免随机测试恰好没生成稀疏排列。
#[test]
fn sparse_order_example_keeps_reorder_then_delete_result() {
    let mut engine = synthetic(4);
    let applied = engine.apply_decision(&[3, 0, 1], &[1]);
    assert_eq!(engine.candidates(), ["词3", "词0", "词2"]);
    assert_eq!(
        applied,
        crate::Applied {
            removed: 1,
            reordered: true
        }
    );
}
