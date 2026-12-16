//! Cold, single-recompute evaluation with production publication and no neural reranking.
use super::common::real_assets;
use crate::{Composition, Config, Engine, Script, features};
use std::sync::Arc;

fn normalize(t: &str) -> String {
    t.chars()
        .map(|c| match c {
            '她' | '它' => '他',
            '地' | '得' => '的',
            _ => c,
        })
        .collect()
}

#[test]
#[ignore = "release corpus comparison with real assets"]
fn conditional_eval() {
    let (dict, gram) = real_assets().expect("production assets");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let gram = match std::env::var("LY_ABLATE").as_deref() {
        Ok("conditional") => Arc::new(
            lueying_dict::gram::Gram::open_collocation(&root.join("collocation.bin")).unwrap(),
        ),
        Ok("internal") => {
            let model =
                lueying_dict::conditional::ConditionalModel::open(&root.join("conditional.bin"))
                    .unwrap()
                    .with_internal_pairs(false);
            Arc::new(
                lueying_dict::gram::Gram::open_collocation(&root.join("collocation.bin"))
                    .unwrap()
                    .with_conditional(model),
            )
        }
        Err(std::env::VarError::NotPresent) => {
            assert!(
                gram.conditional().is_some(),
                "conditional asset missing or invalid"
            );
            gram
        }
        _ => panic!("LY_ABLATE supports conditional or internal"),
    };
    let modules = Arc::new(features::builtins(Script::Simplified));
    let corpus = std::fs::read_to_string(std::env::var("LY_CASES").unwrap()).unwrap();
    let lines: Vec<_> = corpus
        .lines()
        .filter(|s| !s.starts_with('#') && !s.is_empty())
        .collect();
    let rows = std::thread::scope(|scope| {
        let jobs: Vec<_> = lines
            .chunks(lines.len().div_ceil(16))
            .map(|part| {
                let (dict, gram, modules) = (&dict, &gram, &modules);
                scope.spawn(move || {
                    let mut out = String::new();
                    for line in part {
                        let mut fields = line.split('\t');
                        let group = fields.next().unwrap();
                        let _source = fields.next();
                        let raw = fields.next().unwrap();
                        let want = fields.next().unwrap();
                        let ctx = fields.next().unwrap_or_default();
                        let mut e = Engine::new(dict.clone(), Config::default())
                            .with_gram(gram.clone())
                            .with_modules(modules.clone());
                        e.set_context(ctx);
                        if group.starts_with("mask") {
                            e.set_word_mask([want]);
                        }
                        e.comp = Some(Composition {
                            raw: raw.into(),
                            cursor: raw.len(),
                            seg_spans: vec![],
                        });
                        e.recompute();
                        let expected = normalize(want);
                        let list = e.candidates_detailed();
                        let rank = list
                            .iter()
                            .position(|c| normalize(&c.text) == expected)
                            .map_or(0, |i| i + 1);
                        let first = list.first().map_or("", |c| &c.text);
                        let pooled = rank > 0
                            || e.hidden_candidates()
                                .iter()
                                .any(|c| normalize(&c.text) == expected);
                        out += &format!("{group}\t{raw}\t{want}\t{rank}\t{first}\t{pooled}\n");
                        if group.ends_with("probe") {
                            eprintln!(
                                "{raw} {:?} {:?}",
                                list.iter()
                                    .take(5)
                                    .map(|c| (&c.text, c.score, &c.words))
                                    .collect::<Vec<_>>(),
                                list.iter()
                                    .chain(e.hidden_candidates())
                                    .find(|c| c.text == want)
                                    .map(|c| c.score)
                            );
                        }
                    }
                    out
                })
            })
            .collect();
        jobs.into_iter()
            .map(|j| j.join().unwrap())
            .collect::<String>()
    });
    std::fs::write(std::env::var("LY_ROWS").unwrap(), rows).unwrap();
}
