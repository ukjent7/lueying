//! 在源列定稿后重查简拼桶。根切片只缓存静态部分，避免复用旧前缀的条件分。
//! 只使用已有的合法读法和已通过 finish 检查的终点，不新增音节图边。
use super::*;

const SCAN: usize = 192;
const HISTORIES: usize = 3;
const SLOTS: usize = 4;
// 条件筛选入围的长尾词补偿 1 nat，先验在总分中只占一半。
const RESCUE_PRIOR: f64 = 2.0;

// 进程级开关。解码图、末列快照和词典缓存的生命周期内策略必须一致。
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LUEYING_FRONTIER_DECODE").as_deref() == Ok("on"))
}

// 只认连续复现的多字词。单字命中太常见，重复出现也只计一次。
fn repeat(context: &str, word: &str, chars: usize) -> f64 {
    if chars >= 2 && context.contains(word) {
        5.0
    } else {
        0.0
    }
}

pub(super) fn reserve(
    nodes: &mut Vec<Arc<Node>>,
    columns: &[Column],
    edges: &[Vec<Unit>],
    lexicon: &mut Lexicon<'_>,
    input: &Input<'_>,
    final_column: bool,
) {
    let Some(model) = input.language.conditional() else {
        return;
    };
    // 从后往前追加，保持 batch 的同源连续约束，不挤掉用户词或原有静态名额。
    let mut end = nodes.len();
    while end > 0 {
        let start = nodes[end - 1].start;
        let mut begin = end - 1;
        while begin > 0 && nodes[begin - 1].start == start {
            begin -= 1;
        }
        let group = &nodes[begin..end];
        let prev = &columns[start];
        if group.len() >= NODE_CAP && !prev.beam.is_empty() {
            // 歧义边界先保单字回退，否则看双声母词。每组最多重查一个桶。
            for len in 1..=2 {
                let Some(seed) = group.iter().find(|n| {
                    n.trusted
                        && !n.reading.fully_spelled
                        && n.chars == len
                        && n.reading.spans.len() == len
                }) else {
                    continue;
                };
                let units: Vec<_> = seed
                    .reading
                    .spans
                    .iter()
                    .filter_map(|&(a, b)| {
                        edges[a].iter().find(|u| {
                            u.span.1 == b && u.cost == 0. && u.edits == 0 && !u.typo && u.abbrev
                        })
                    })
                    .collect();
                if units.len() != len {
                    continue;
                }
                let hits = lexicon.lookup(&units, seed.exact);
                let limit = if final_column && start == 0 {
                    NODE_CAP_WHOLE
                } else if len == 2 {
                    NODE_CAP_ABBREV
                } else {
                    NODE_CAP
                };
                let mut best = Vec::new();
                for hit in hits.iter().take(SCAN).skip(limit) {
                    if !hit.dictionary || hit.chars != len {
                        continue;
                    }
                    let mut score = f64::NEG_INFINITY;
                    for history in prev.tails.iter().take(HISTORIES).filter_map(|t| t.chars) {
                        let (_, lp) = model.score_prepared(history, &hit.word);
                        score = score.max(lp);
                    }
                    score += repeat(input.context, &hit.word, len);
                    if score > -6. * len as f64 {
                        best.push((score, hit));
                    }
                }
                // 稳定排序，同分仍按词典召回序。先过滤另一个切分已经提供的词。
                best.sort_by(|a, b| b.0.total_cmp(&a.0));
                let mut extra: Vec<Arc<Node>> = Vec::new();
                for (_, h) in best {
                    if group.iter().chain(&extra).any(|n| n.word == h.word) {
                        continue;
                    }
                    extra.push(Arc::new(Node {
                        word: h.word.clone(),
                        lexical: h.prior + RESCUE_PRIOR,
                        personal: h.personal,
                        freq: h.freq,
                        level: h.level,
                        learned: h.learned,
                        ..(**seed).clone()
                    }));
                    if extra.len() == SLOTS {
                        break;
                    }
                }
                if !extra.is_empty() {
                    nodes.splice(end..end, extra);
                }
                break;
            }
        }
        end = begin;
    }

    // 总分中的词先验系数是 0.5（见 language::total_gain）。在批量评分之前
    // 修改本列的先验，束选择、标量复算和前缀候选共享同一值，根缓存不变。
    apply_repeats(nodes, input.context);
}

pub(super) fn apply_repeats(nodes: &mut [Arc<Node>], context: &str) {
    for n in nodes {
        if n.trusted && !n.reading.fully_spelled {
            let boost = repeat(context, &n.word, n.chars);
            if boost > 0. {
                Arc::make_mut(n).lexical += 2. * boost;
            }
        }
    }
}
