//! Offline E1 export. See tools/eval_scaffold/README.md for schema and usage.
use lueying_core::v1::{
    brain_stat::StatBrain,
    generation::{LoadedBrain, Manifest},
    solver::CandidateEngine,
    *,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    path::Path,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Engine<'a> = CandidateEngine<'a, StatBrain<'a>>;

#[derive(Deserialize)]
struct Id {
    row_id: String,
}

#[derive(Deserialize)]
struct Request {
    row_id: String,
    cluster_id: String,
    category: String,
    pinyin: String,
    #[serde(default)]
    context: String,
    contaminated_fit: bool,
    exclude_from_clean: bool,
}

fn query<'a>(raw: &'a str, assets: &'a Assets) -> Query<'a> {
    let grant = Grant {
        select: true,
        learn: true,
        ..Default::default()
    };
    Query {
        raw,
        cursor: RawPos::new(raw, raw.len()).unwrap(),
        scheme: SchemeId(0),
        goal: Goal::Compose,
        context: AuthorizedContext {
            left: "",
            right: "",
        },
        grant,
        options: &Options { digest: [0; 32] },
        assets,
        profile: ProfileView {
            scope: Scope(0),
            revision: Revision(0),
            permission_epoch: Epoch(0),
            index: None,
        },
        stamp: InputStamp {
            raw: raw.into(),
            cursor: raw.len(),
            grant,
            assets: assets.digest,
            ..Default::default()
        },
    }
}

fn describe(a: &Action, raw: &str) -> Value {
    json!({
        "display": &*a.display,
        "cut": a.cut().map(RawPos::byte),
        "complete": a.rest(raw) == Some(""),
        "score": a.score,
        "route": format!("{:?}", a.quality.route),
        "reason": format!("{:?}", a.quality.reason),
        "exact": a.flags.exact,
        "alias": a.alias(),
        "lexical_dictionary": a.flags.lexical_dictionary,
        "continuable": a.flags.continuable,
        "ambiguous": a.evidence.iter().any(|e| e.ambiguous),
        "sources": a.evidence.iter().map(|e| e.source.0).collect::<Vec<_>>(),
        "segment_ends": a.evidence.iter().map(|e| e.raw.end().byte()).collect::<Vec<_>>(),
        "has_estimate": a.quality.estimate.is_some()
    })
}

// Neither row identity, suite metadata nor a reference can enter the query.
fn solve(engine: &Engine, assets: &Assets, raw: &str, left: Option<&str>) -> Value {
    let (page, trace) = engine.observe_e1(&query(raw, assets));
    let rival = trace.rival(raw);
    let pool: Vec<_> = trace
        .pool
        .iter()
        .enumerate()
        .map(|(rank, e)| {
            let mut v = describe(&e.action, raw);
            v["before_compositions"] = json!(format!("{:?}", e.before_compositions));
            v["after_compositions"] = json!(format!("{:?}", e.after_compositions));
            v["composed_long"] = json!(e.composed_long);
            v["aligned_syllables"] = json!(e.aligned_syllables);
            if rank == 0 || Some(rank) == rival {
                v["lm"] = json!(engine.e1_language(e, left));
            }
            v
        })
        .collect();
    let top = trace.pool.first().map(|e| &e.action);
    let first_window = page.first_window();
    let slot = top.and_then(|a| first_window.iter().position(|b| a.effect == b.effect));
    let status = top.map(|a| match a.quality.route {
        Route::Abstain => "rejected",
        Route::PassLater => "deferred",
        _ if slot == Some(0) => "first",
        _ => "other",
    });
    let margin = rival.map(|i| {
        trace.pool[0]
            .action
            .score
            .saturating_sub(trace.pool[i].action.score)
    });
    let difference = rival.map(|i| {
        let a = &trace.pool[0].action.display;
        let b = &trace.pool[i].action.display;
        let pairs = a.chars().zip(b.chars());
        let mismatches = a.chars().count().abs_diff(b.chars().count())
            + pairs.clone().filter(|(x, y)| x != y).count();
        json!({
            "different_chars": mismatches,
            "common_prefix": pairs.take_while(|(x,y)| x == y).count()
        })
    });
    json!({
        "keys": raw,
        "left_context_enabled": left.is_some(),
        "left_context_nonempty": left.is_some_and(|s| !s.is_empty()),
        "first_window": first_window.iter().map(|a| describe(a, raw)).collect::<Vec<_>>(),
        "pool": pool,
        "pool_rank": top.map(|_| 0),
        "candidate_text": top.map(|a| &*a.display),
        "p0_status": status,
        "p0_window_index": slot,
        "margin": margin,
        "rival_rank": rival,
        "rival_difference": difference,
        "surface_lead": trace.surface_lead,
        "arm_scores_json": {},
        "disagreement_tags": "unscored"
    })
}

fn export_row(
    engine: &Engine,
    assets: &Assets,
    r: &Request,
    left: bool,
    reference: Option<&str>,
) -> Result<Value> {
    let mut v = solve(
        engine,
        assets,
        &r.pinyin,
        left.then_some(r.context.as_str()),
    );
    v["row_id"] = json!(r.row_id);
    v["cluster_id"] = json!(r.cluster_id);
    v["fold"] = json!("fit");
    v["category"] = json!(r.category);
    if let Some(line) = reference {
        #[derive(Deserialize)]
        struct Answer {
            row_id: String,
            expected: String,
        }
        let answer = serde_json::from_str::<Answer>(line)?;
        if answer.row_id != r.row_id || answer.expected.trim().is_empty() {
            return Err(format!("missing or mismatched reference for {}", r.row_id).into());
        }
        v["target_text"] = json!(answer.expected);
    }
    Ok(v)
}

fn whitelist(path: &str) -> Result<BTreeMap<String, String>> {
    let mut ids = BTreeMap::new();
    for line in fs::read_to_string(path)?.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [id, cluster, fold] = fields[..] else {
            return Err("invalid split format".into());
        };
        if fold != "fit" {
            continue;
        }
        if !id.starts_with("eval-v2-dev:") && !id.starts_with("eval-v3-dev:")
            || cluster.is_empty()
            || ids.insert(id.to_owned(), cluster.to_owned()).is_some()
        {
            return Err("invalid or duplicate fit entry".into());
        }
    }
    if ids.is_empty() {
        return Err("empty fit split".into());
    }
    Ok(ids)
}

fn main() -> Result<()> {
    let usage = "expected --suite FILE --splits FILE --fold fit --assets DIR --out FILE [--category clause-full] [--left-context] [--with-target]";
    let mut opts = BTreeMap::new();
    let mut flags = BTreeSet::new();
    let mut args = env::args().skip(1);
    while let Some(key) = args.next() {
        match key.as_str() {
            "--left-context" | "--with-target" => {
                if !flags.insert(key) {
                    return Err(usage.into());
                }
            }
            "--suite" | "--splits" | "--fold" | "--assets" | "--out" | "--category" => {
                if opts.insert(key, args.next().ok_or(usage)?).is_some() {
                    return Err(usage.into());
                }
            }
            _ => return Err(usage.into()),
        }
    }
    let opt = |key: &str| opts.get(key).map(String::as_str).ok_or(usage);
    if opt("--fold")? != "fit" {
        return Err(usage.into());
    }
    let ids = whitelist(opt("--splits")?)?;
    let mut rows = BTreeMap::new();
    for line in BufReader::new(File::open(opt("--suite")?)?).lines() {
        let line = line?;
        let id = serde_json::from_str::<Id>(&line)?.row_id;
        let Some(cluster) = ids.get(&id) else {
            continue;
        };
        let r: Request = serde_json::from_str(&line)?;
        if r.cluster_id != *cluster
            || r.contaminated_fit
            || r.exclude_from_clean
            || rows.contains_key(&id)
        {
            return Err(format!("invalid fit row {id}").into());
        }
        rows.insert(id, (r, flags.contains("--with-target").then_some(line)));
    }
    if rows.len() != ids.len() {
        return Err("missing fit rows".into());
    }
    if let Some(cat) = opts.get("--category") {
        let prefix = format!("{cat}-");
        rows.retain(|_, (r, _)| r.category == *cat || r.category.starts_with(&prefix));
        if rows.is_empty() {
            return Err("empty category".into());
        }
    }
    let dir = Path::new(opt("--assets")?).canonicalize()?;
    let manifest = Manifest::unsigned_candidate(&dir, &fs::read(dir.join("manifest.json"))?)?;
    manifest.check_directory(
        dir.file_name()
            .and_then(|s| s.to_str())
            .ok_or("generation")?,
    )?;
    let base = fs::read(dir.join("base.lyb"))?;
    let language = fs::read(dir.join("language.lym"))?;
    let g = manifest.load(&base, &language)?;
    let LoadedBrain::Stat(brain) = g.brain else {
        return Err("expected V1 StatBrain".into());
    };
    let assets = Assets {
        digest: g.digests[0],
        brain: brain.contract(),
    };
    let engine = CandidateEngine::new(g.lex, *brain, Default::default());
    let mut out = BufWriter::new(File::create_new(opt("--out")?)?);
    for (r, line) in rows.values() {
        let v = export_row(
            &engine,
            &assets,
            r,
            flags.contains("--left-context"),
            line.as_deref(),
        )?;
        serde_json::to_writer(&mut out, &v)?;
        writeln!(out)?;
    }
    out.flush()?;
    eprintln!("fit rows: {}", rows.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Engine<'static>, Assets) {
        let engine = CandidateEngine::new(
            channel::Lexicon::small(&[("ni", "你拟"), ("hao", "好")]),
            StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            Default::default(),
        );
        let assets = Assets {
            digest: [7; 32],
            brain: engine.contract(),
        };
        (engine, assets)
    }

    #[test]
    fn answers_are_optional_and_only_joined_after_solving() {
        let (engine, assets) = fixture();
        let mut row = json!({"row_id":"demo","cluster_id":"c","category":"clause-full","pinyin":"ni","contaminated_fit":false,"exclude_from_clean":false});
        let request = serde_json::from_value(row.clone()).unwrap();
        let plain = export_row(&engine, &assets, &request, false, None).unwrap();
        assert!(plain.get("target_text").is_none());
        assert!(!plain["pool"].as_array().unwrap().is_empty());
        for answer in ["secret-one", "secret-two"] {
            row["expected"] = json!(answer);
            let line = row.to_string();
            let request = serde_json::from_str(&line).unwrap();
            assert_eq!(
                plain,
                export_row(&engine, &assets, &request, false, None).unwrap()
            );
            let mut joined = export_row(&engine, &assets, &request, false, Some(&line)).unwrap();
            assert_eq!(
                joined.as_object_mut().unwrap().remove("target_text"),
                Some(json!(answer))
            );
            assert_eq!(plain, joined);
        }
    }

    #[test]
    fn cold_bytes_and_missing_competition() {
        let (engine, assets) = fixture();
        let one = solve(&engine, &assets, "ni", None);
        assert_eq!(
            one["margin"],
            one["pool"][0]["score"].as_i64().unwrap() - one["pool"][1]["score"].as_i64().unwrap()
        );
        let solo = solve(&engine, &assets, "hao", None);
        assert!(solo["margin"].is_null() && solo["rival_rank"].is_null());
        let empty = solve(&engine, &assets, "", None);
        assert!(empty["candidate_text"].is_null() && empty["pool_rank"].is_null());
        assert_eq!(
            serde_json::to_vec(&one).unwrap(),
            serde_json::to_vec(&solve(&engine, &assets, "ni", None)).unwrap()
        );
    }
}
