//! Offline attribution for clean full/initial tasks. Never inject a target into
//! the beam. The graph upper bound is after channel construction and before
//! conditional proposal filtering, and does not imply ordinary-page admission.
use super::*;
use std::collections::HashSet;

#[test]
#[ignore = "requires paired V1_ASSETS and clean TASKS"]
fn losses() {
    let root = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap());
    let base = std::fs::read(root.join("base.lyb")).unwrap();
    let lm = std::fs::read(root.join("language.lym")).unwrap();
    let (lex, brain) = brain_stat::paired(&base, &lm, [0; 32]).unwrap();
    let assets = Assets {
        digest: [0; 32],
        brain: brain.contract(),
    };
    let engine = CandidateEngine::new(lex, brain, Default::default());
    for task in std::fs::read_to_string(std::env::var_os("TASKS").unwrap())
        .unwrap()
        .lines()
    {
        let fields: Vec<_> = task.split('\t').collect();
        if !matches!(fields[0], "full" | "initial") {
            continue;
        }
        let raw = fields[2];
        assert!(raw.bytes().all(|b| b.is_ascii_lowercase()));
        let q = stage3::query(raw, &assets);
        let target = fields[3];
        let cut = fields[4].parse::<usize>().unwrap();
        let p = engine.brain.prepare(&q, &mut EncodeCache(vec![]));
        let graph = engine.graph(&q, &p, raw, false, 0);
        // Which target byte offsets can still reach the required final
        // effect? A word arc can leap over an absent character prefix.
        let mut live = vec![HashSet::new(); graph.len()];
        live[raw.len()].insert(target.len());
        for j in (1..graph.len()).rev() {
            let (earlier, here) = live.split_at_mut(j);
            for &end in &here[0] {
                for edge in &graph[j] {
                    if let Some(before) = target[..end].strip_suffix(edge.text.as_str()) {
                        earlier[edge.start].insert(before.len());
                    }
                }
            }
        }
        let mut cols = vec![vec![Path {
            h: engine.graph_history(&q, &p),
            han_len: Some(0),
            ..Default::default()
        }]];
        let mut made = 0;
        let mut kept = 0;
        for j in 1..graph.len() {
            let depth = |row: &Column| {
                row.iter()
                    .filter(|a| live[j].contains(&a.text.len()) && target.starts_with(&a.text))
                    .map(|a| a.text.len())
                    .max()
                    .unwrap_or(0)
            };
            let row = engine.column(&q, &p, &cols, &graph[j], "", false);
            made = made.max(depth(&row));
            let row = if j == raw.len() {
                row
            } else {
                engine.prune(&q, row)
            };
            kept = kept.max(depth(&row));
            cols.push(row);
        }
        let stage = if !live[0].contains(&0) {
            "graph"
        } else if kept == target.len() {
            "terminal"
        } else if made > kept {
            "beam"
        } else {
            "proposal"
        };
        let mut all = engine.search(&q, raw, "", false, false, Ends::All);
        all.sort_by(|a, b| {
            let key = |a: &Action| (a.alias(), Reverse(a.score), !a.flags.exact);
            key(a).cmp(&key(b)).then(a.display.cmp(&b.display))
        });
        let mut seen = HashSet::new();
        all.retain(|a| seen.insert(a.effect.clone()));
        let rank = |j, text: &str| {
            all.iter()
                .filter(|a| a.cut().unwrap().byte() == j)
                .position(|a| &*a.display == text)
        };
        let full = rank(raw.len(), target);
        assert_eq!(full.is_some(), stage == "terminal");
        let short = rank(cut, &target.chars().take(2).collect::<String>());
        let page = engine.offline(&q, false, false);
        let rare = |a: &Action| a.display.chars().any(|c| token(c) == 3);
        println!(
            "LOSS {}",
            serde_json::json!([
                fields[0],
                fields[1],
                stage,
                target[..kept].chars().count(),
                full,
                short,
                page.first_window()
                    .iter()
                    .filter(|a| a.rest(raw) == Some(""))
                    .count(),
                page.first_window().first().is_some_and(rare),
                page.first_window().iter().filter(|a| rare(a)).count(),
                page.items()
                    .iter()
                    .position(|a| a.rest(raw) == Some("") && &*a.display == target),
            ])
        );
    }
}
