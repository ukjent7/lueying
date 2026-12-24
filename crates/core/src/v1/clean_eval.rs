use super::*;
use brain_stat::*;
use serde_json::json;
use solver::CandidateEngine;
use stage3::{query, usage};
use std::{fs, time::Instant};

#[test]
#[ignore]
fn replay() {
    let root = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap());
    let b = fs::read(root.join("base.lyb")).unwrap();
    let l = fs::read(root.join("language.lym")).unwrap();
    let mode = std::env::var("RUN_MODE").unwrap();
    let data = fs::read_to_string(std::env::var_os("TASKS").unwrap()).unwrap();
    if mode == "fit" || mode == "conf" || mode == "kbest" {
        if let Ok(raw_sha) = std::env::var("VERIFIED_SHA")
            && raw_sha != "null"
        {
            use generation::{LoadedBrain, load_generation};
            let expected: [Digest; 2] = serde_json::from_str(&raw_sha).unwrap();
            let (lex, brain) = load_generation(&b, &l, expected).unwrap();
            match brain {
                LoadedBrain::Neural(mut net) => {
                    net.stat_mut().calibration.params = MARGIN_PROFILE;
                    net.stat_mut().calibration.validated.clear();
                    net.stat_mut().calibration.bounds.clear();
                    for i in collection_buckets() {
                        net.stat_mut()
                            .calibration
                            .validated
                            .insert(BucketId(i), [1; 3]);
                    }
                    return run(lex, *net, &mode, &data);
                }
                LoadedBrain::Phrase(mut brain) => {
                    brain.stat_mut().calibration.params = MARGIN_PROFILE;
                    brain.stat_mut().calibration.validated.clear();
                    brain.stat_mut().calibration.bounds.clear();
                    for i in collection_buckets() {
                        brain
                            .stat_mut()
                            .calibration
                            .validated
                            .insert(BucketId(i), [1; 3]);
                    }
                    return run(lex, *brain, &mode, &data);
                }
                LoadedBrain::Stat(_) => panic!("expected signed learned generation for fit"),
            }
        }
        let (lex, mut brain) = paired(&b, &l, [0; 32]).unwrap();
        let phrase_bytes = brain
            .lm
            .as_ref()
            .map(|lm| lm.components()[4])
            .filter(|bytes| bytes.starts_with(b"PGR1"));
        if let Some(bytes) = phrase_bytes {
            let mut phrase = match brain_phrase::PhraseBrain::load(brain, bytes) {
                Ok(phrase) => phrase,
                Err((error, _)) => panic!("invalid phrase diagnostic asset: {error}"),
            };
            phrase.stat_mut().calibration.params = MARGIN_PROFILE;
            for i in collection_buckets() {
                phrase
                    .stat_mut()
                    .calibration
                    .validated
                    .insert(BucketId(i), [1; 3]);
            }
            return run(lex, phrase, &mode, &data);
        }
        // Expose bucket IDs through non-admitting estimates for collection only.
        brain.calibration.params = MARGIN_PROFILE;
        for i in collection_buckets() {
            brain.calibration.validated.insert(BucketId(i), [1; 3]);
        }
        return run(lex, brain, &mode, &data);
    }
    use generation::{LoadedBrain, load_generation};
    let expected: [Digest; 2] =
        serde_json::from_str(&std::env::var("VERIFIED_SHA").unwrap()).unwrap();
    let (lex, brain) = load_generation(&b, &l, expected).unwrap();
    match brain {
        LoadedBrain::Stat(stat) => run(lex, *stat, &mode, &data),
        LoadedBrain::Neural(net) => run(lex, *net, &mode, &data),
        LoadedBrain::Phrase(brain) => run(lex, *brain, &mode, &data),
    }
}
/// Every structural bucket plus every margin-ladder level of bit-512 groups.
fn collection_buckets() -> impl Iterator<Item = u64> {
    use solver::policy::V1Policy;
    (0..6144u64).flat_map(|i| {
        let levels = if i & 512 != 0 {
            V1Policy::MARGIN_LEVELS
        } else {
            1
        };
        (0..levels).map(move |l| i | l << V1Policy::MARGIN_LEVEL_SHIFT)
    })
}
fn run<'a, B: Proposer>(lex: channel::Lexicon<'a>, brain: B, mode: &str, data: &str) {
    let assets = Assets {
        digest: [0; 32],
        brain: brain.contract(),
    };
    let e = CandidateEngine::new(lex, brain, Default::default());
    if mode == "long" {
        return run_long(&e, &assets, data);
    }
    let contexts = contexts(data);
    let mut times = vec![];
    let mut passed = 0;
    let start = usage().0;
    for (line_no, line) in data.lines().enumerate() {
        let fields: Vec<_> = line.split('\t').collect();
        let (raw, target) = (fields[2], fields[3]);
        e.clear();
        if mode == "prefix" {
            // Diagnostic only: >2-grapheme first-window passes while typing.
            // A pass is on-target if it spells a prefix of the target and
            // consumes every key typed so far.
            let (mut n, mut ok) = (0, 0);
            for i in 1..=raw.len() {
                let q = query(&raw[..i], &assets);
                let p = e.offline(&q, true, true);
                for a in p.first_window() {
                    if a.quality.route == Route::Pass && visible(&a.display) > 2 {
                        n += 1;
                        ok += (target.starts_with(&*a.display) && a.rest(&raw[..i]) == Some(""))
                            as u32;
                    }
                }
            }
            println!("ROW {}", json!([fields[0], n, ok]));
            continue;
        }
        if mode == "hot" {
            for i in 1..=raw.len() {
                let mut q = query(&raw[..i], &assets);
                if let Some(ctx) = &contexts {
                    q.context.left = &ctx[line_no];
                }
                let t = Instant::now();
                let p = e.offline(&q, true, true);
                times.push(t.elapsed().as_nanos() as u64);
                passed += p
                    .first_window()
                    .iter()
                    .filter(|a| a.quality.route == Route::Pass)
                    .count();
            }
            continue;
        }
        let q = query(raw, &assets);
        if mode == "kbest" {
            // Diagnostic only: distinct complete effects ranked by best score.
            let ends = match std::env::var("KB_ENDS").as_deref() {
                Ok("margin") => solver::Ends::Margin,
                Ok("cal") => solver::Ends::Calibrated,
                _ => solver::Ends::All,
            };
            // KB_REF=1: exhaustive reference traversal (no shortlist, no beam).
            let reference = std::env::var_os("KB_REF").is_some();
            let (actions, guidance) = e.search_ranked(&q, raw, "", false, reference, ends);
            let mut best: Vec<(i64, &Action)> = vec![];
            for a in actions
                .iter()
                .filter(|a| a.rest(raw) == Some("") && !a.alias())
            {
                if let Some(v) = best.iter_mut().find(|v| v.1.display == a.display) {
                    if a.score > v.0 {
                        *v = (a.score, a);
                    }
                } else {
                    best.push((a.score, a));
                }
            }
            best.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.display.cmp(&y.1.display)));
            // Preserve the raw kbest format and calibration gaps. Indices
            // refer to the distinct complete effects in the following row.
            if ends == solver::Ends::All
                && std::env::var_os("KB_SURFACE").is_some()
                && let Some(g) = guidance
            {
                let n = g.order.len().min(best.len());
                println!("ORDER {}", json!(&g.order[..n]));
            }
            let top = best.first().map(|v| v.0).unwrap_or(0);
            println!(
                "ROW {}",
                json!([
                    fields[0],
                    target,
                    best.iter().position(|v| &*v.1.display == target),
                    best.len(),
                    best.iter().take(32).map(|v| top - v.0).collect::<Vec<_>>(),
                    best.iter()
                        .take(32)
                        .map(|v| &*v.1.display)
                        .collect::<Vec<_>>(),
                    best.iter()
                        .take(32)
                        .map(|v| v.1.flags.exact)
                        .collect::<Vec<_>>(),
                    best.iter()
                        .take(32)
                        .map(|v| v.1.evidence.len())
                        .collect::<Vec<_>>()
                ])
            );
            continue;
        }
        if mode == "conf" {
            // Diagnostic only: score geometry of complete effects, no gate.
            let actions = e.search(&q, raw, "", false, false, solver::Ends::Margin);
            let mut best: Vec<(i64, &Action)> = vec![];
            for a in actions
                .iter()
                .filter(|a| a.rest(raw) == Some("") && !a.alias())
            {
                if let Some(v) = best.iter_mut().find(|v| v.1.effect == a.effect) {
                    if a.score > v.0 {
                        *v = (a.score, a);
                    }
                } else {
                    best.push((a.score, a));
                }
            }
            best.sort_by_key(|x| std::cmp::Reverse(x.0));
            let top = best.first().map(|v| v.0).unwrap_or(0);
            let ok = q.context.left.is_empty() && q.scheme.0 == 0 && q.goal == Goal::Compose;
            println!(
                "ROW {}",
                json!([
                    fields[0],
                    target.chars().count(),
                    best.iter().position(|v| &*v.1.display == target),
                    best.first().map(|v| visible(&v.1.display)),
                    best.first().map(|v| v.1.flags.exact),
                    best.iter().take(6).map(|v| top - v.0).collect::<Vec<_>>(),
                    ok,
                    best.first().map(|v| v
                        .1
                        .evidence
                        .iter()
                        .map(|e| e.source.0)
                        .collect::<Vec<_>>()),
                    top,
                    best.get(1).map(|v| visible(&v.1.display)),
                    best.first()
                        .map(|v| v.1.evidence.iter().filter(|e| e.ambiguous).count()),
                    best.first().map(|v| v
                        .1
                        .evidence
                        .iter()
                        .map(|e| e.tier as u8)
                        .collect::<Vec<_>>()),
                    best.first().map(|v| &*v.1.display),
                    best.get(1).map(|v| &*v.1.display),
                    target
                ])
            );
            continue;
        }
        let open = if mode == "fit" {
            // Only the highest-scoring complete effect can receive a label.
            // Retain its distinct competitor and all winning explanations.
            let mut actions = e.search(&q, raw, "", false, false, solver::Ends::Margin);
            restrict_margin(&q, &mut actions, e.stat_calibration());
            action::project_inner(q.stamp.clone(), actions, &[], false)
        } else {
            e.offline(&q, false, false)
        };
        let whole = |a: &Action| a.rest(raw) == Some("") && &*a.display == target;
        let rank = open.items().iter().position(whole);
        let labels: Vec<_> = open
            .items()
            .iter()
            .filter(|a| visible(&a.display) > 2)
            .filter_map(|a| {
                a.quality
                    .estimate
                    .map(|v| (v.bucket.0, whole(a), v.good_bp(), v.junk_bp()))
            })
            .collect();
        if mode == "fit" {
            println!("ROW {}", json!(labels));
            continue;
        }
        let page = e.offline(&q, false, true);
        if mode == "eval" {
            assert_eq!(page, e.cold_check(&q), "{raw}");
        }
        let slots = page.first_window();
        let mut rest = raw;
        let mut left = String::new();
        let mut steps = 0;
        let mut current = page.clone();
        if target.chars().count() > 2 && fields.len() > 4 && fields[4] != "-" {
            while !rest.is_empty() && steps < 16 {
                let gold = &target[left.len()..];
                let Some((index, a)) = current
                    .first_window()
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| {
                        gold.starts_with(&*a.display)
                            && a.rest(rest).is_some_and(|v| v.len() < rest.len())
                            && (steps != 0
                                || (visible(&a.display) == 2
                                    && a.cut().is_some_and(|c| c.byte().to_string() == fields[4])))
                    })
                    .max_by_key(|(_, a)| a.display.len())
                else {
                    break;
                };
                stage3::select_checked(&current, index, rest);
                left.push_str(&a.display);
                steps += 1;
                rest = a.rest(rest).unwrap();
                if rest.is_empty() {
                    break;
                }
                let mut next = query(rest, &assets);
                next.context.left = &left;
                current = e.offline(&next, false, true);
            }
        }
        let two = steps > 0;
        let finish = rest.is_empty() && left == target;
        let longs = |s: &[Action]| s.iter().filter(|a| visible(&a.display) > 2).count();
        println!(
            "ROW {}",
            json!([
                rank,
                slots.iter().position(whole),
                longs(slots),
                longs(page.items()),
                two,
                finish,
                slots.len(),
                labels,
                longs(open.items()),
                slots
                    .iter()
                    .any(|a| visible(&a.display) > 2 && a.rest(raw) == Some("")),
                steps
            ])
        );
    }
    if mode == "hot" {
        let (cpu, rss) = usage();
        times.sort_unstable();
        let n = times.len();
        println!(
            "ROW {}",
            json!({"keys":n,"passes":passed,"cpu_ns":(cpu-start)/n as u64,"rss":rss,"p50":times[n/2],"p95":times[n*95/100],"p99":times[n*99/100]})
        );
    }
}

fn contexts(data: &str) -> Option<Vec<String>> {
    let contexts: Option<Vec<String>> = std::env::var_os("LONG_CONTEXT").map(|path| {
        fs::read_to_string(path)
            .expect("LONG_CONTEXT")
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .expect("context json")
                    .get("left_doc")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned()
            })
            .collect()
    });
    if let Some(contexts) = &contexts {
        assert_eq!(
            contexts.len(),
            data.lines().count(),
            "LONG_CONTEXT row count"
        );
    }
    contexts
}

fn run_long<B: Proposer>(e: &CandidateEngine<'_, B>, assets: &Assets, data: &str) {
    let contexts = contexts(data);
    for (line_no, line) in data.lines().enumerate() {
        let fields: Vec<_> = line.split('\t').collect();
        assert!(fields.len() >= 4, "long task columns");
        let (raw, target) = (fields[2], fields[3]);
        let mut q = query(raw, assets);
        if let Some(ctx) = &contexts {
            q.context.left = ctx.get(line_no).map_or("", String::as_str);
        }
        e.clear();
        let page = e.offline(&q, false, true);
        assert_eq!(page, e.cold_check(&q), "{raw}");
        let complete = |a: &Action| a.rest(raw) == Some("");
        let longs: Vec<_> = page
            .items()
            .iter()
            .filter(|a| visible(&a.display) > 2)
            .collect();
        let complete_longs: Vec<_> = page
            .items()
            .iter()
            .filter(|a| complete(a))
            .filter(|a| visible(&a.display) > 2)
            .collect();
        let target_at =
            |xs: &[&Action]| xs.iter().position(|a| complete(a) && &*a.display == target);
        let dictionary = complete_longs
            .iter()
            .filter(|a| a.trusted_lexical_long())
            .count();
        // Deduplication can mark evidence ambiguous after admission.
        let composed = complete_longs
            .iter()
            .filter(|a| {
                matches!(a.quality.reason, Reason::HeuristicFirst | Reason::Heuristic)
                    || a.composed_long()
            })
            .count();
        let wrong = complete_longs
            .iter()
            .filter(|a| &*a.display != target)
            .count();
        println!(
            "ROW {}",
            json!({
                "doc": fields[1],
                "kind": fields[0],
                "raw": raw,
                "target": target,
                "left": q.context.left,
                "window": page.first_window().iter().map(|a| (
                    &*a.display, a.cut().unwrap().byte(), format!("{:?}", a.quality.reason)
                )).collect::<Vec<_>>(),
                "first5": page
                    .first_window()
                    .iter()
                    .take(5)
                    .map(|a| &*a.display)
                    .collect::<Vec<_>>(),
                "long_first_window": page.first_window().iter().any(|a| visible(&a.display) > 2),
                "long_any": !longs.is_empty(),
                "target_first": target_at(&page.first_window().iter().collect::<Vec<_>>()),
                "target_top5": page
                    .first_window()
                    .iter()
                    .take(5)
                    .any(|a| complete(a) && &*a.display == target),
                "target_any": page.items().iter().any(|a| complete(a) && &*a.display == target),
                "long_count": longs.len(),
                "target_dictionary": complete_longs.iter().any(|a| {
                    a.trusted_lexical_long() && &*a.display == target
                }),
                "dictionary_long": dictionary,
                "composed_long": composed,
                "wrong_long_strict": wrong,
                "left_context": contexts.as_ref().and_then(|v| v.get(line_no)).is_some_and(|s| !s.is_empty())
            })
        );
    }
}
