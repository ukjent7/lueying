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
    if mode == "fit" {
        if let Ok(raw_sha) = std::env::var("VERIFIED_SHA")
            && raw_sha != "null"
        {
            use generation::{LoadedBrain, load_generation};
            let expected: [Digest; 2] = serde_json::from_str(&raw_sha).unwrap();
            let (lex, brain) = load_generation(&b, &l, expected).unwrap();
            let LoadedBrain::Neural(mut net) = brain else {
                panic!("expected neural generation for fit");
            };
            net.stat_mut().calibration.params = MARGIN_PROFILE;
            net.stat_mut().calibration.validated.clear();
            net.stat_mut().calibration.bounds.clear();
            for i in 0..6144 {
                net.stat_mut()
                    .calibration
                    .validated
                    .insert(BucketId(i), [1; 3]);
            }
            return run(lex, *net, &mode, &data);
        }
        let (lex, mut brain) = paired(&b, &l, [0; 32]).unwrap();
        // Expose bucket IDs through non-admitting estimates for collection only.
        brain.calibration.params = MARGIN_PROFILE;
        for i in 0..6144 {
            brain.calibration.validated.insert(BucketId(i), [1; 3]);
        }
        return run(lex, brain, &mode, &data);
    }
    use generation::{LoadedBrain, load_generation};
    let expected: [Digest; 2] =
        serde_json::from_str(&std::env::var("VERIFIED_SHA").unwrap()).unwrap();
    let (lex, brain) = load_generation(&b, &l, expected).unwrap();
    match brain {
        LoadedBrain::Stat(stat) => run(lex, stat, &mode, &data),
        LoadedBrain::Neural(net) => run(lex, *net, &mode, &data),
    }
}
fn run<'a, B: Proposer>(lex: channel::Lexicon<'a>, brain: B, mode: &str, data: &str) {
    let assets = Assets {
        digest: [0; 32],
        brain: brain.contract(),
    };
    let e = CandidateEngine::new(lex, brain, Default::default());
    let mut times = vec![];
    let mut passed = 0;
    let start = usage().0;
    for line in data.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let (raw, target) = (fields[2], fields[3]);
        e.clear();
        if mode == "hot" {
            for i in 1..=raw.len() {
                let q = query(&raw[..i], &assets);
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
        let open = if mode == "fit" {
            // Only the highest-scoring complete effect can receive a label.
            // Retain its distinct competitor and all winning explanations.
            let mut actions = e.search(&q, raw, "", false, false, solver::Ends::Margin);
            restrict_margin(&q, &mut actions, &e.stat_calibration());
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
