//! V1 accuracy evaluator (bench-accuracy pipeline).
//!
//! Loads a V1 generation as an unsigned candidate or a signed release (--key), evaluates dicts
//! TSV corpora row by row with CandidateEngine/Solver, shards deterministically
//! by SHA-256(case_ref), and writes one partial JSON per shard.
//!
//! Parity with crates/core clean_eval (RUN_MODE=eval): the gated page used
//! here is Solver::solve (run gate=true), identical to clean_eval's
//! offline(q,false,true). Differences, by design of the public API:
//! - `rank` is the gated-page rank; clean_eval row[0] is the gate=false
//!   open-page rank, which no public API exposes.
//! - two-step first step uses the engine-internal rule in TWO_STEP_RULE
//!   instead of clean_eval's external TASKS cut column.

use lueying_core::v1::brain_stat::Proposer;
use lueying_core::v1::calibration::sha;
use lueying_core::v1::channel::Settings;
use lueying_core::v1::generation::{Generation, LoadedBrain, Manifest, hex, public_key};
use lueying_core::v1::solver::CandidateEngine;
use lueying_core::v1::{
    Assets, AuthorizedContext, Epoch, Goal, Grant, InputStamp, Options, ProfileView, Query, RawPos,
    Revision, SchemeId, Scope, Scratch, Solver, visible,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub const EVAL_VERSION: &str = "v1-accuracy-eval-1";
pub const TWO_STEP_RULE: &str = "engine-first-window-2char-v1";

struct CaseRow {
    case_ref: String,
    category: String,
    raw: String,
    expected: String,
}

struct CorpusInfo {
    path: String,
    sha256: String,
    rows: u64,
}

fn make_query<'a>(raw: &'a str, assets: &'a Assets) -> Query<'a> {
    let grant = Grant {
        select: true,
        learn: true,
        context: true,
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
            ..Default::default()
        },
    }
}

fn shard_of(case_ref: &str, total: u64) -> u64 {
    let digest = sha(case_ref.as_bytes());
    let first = u64::from_be_bytes(digest[..8].try_into().unwrap());
    first % total
}

fn err<T>(msg: String) -> Result<T, String> {
    Err(msg)
}

fn evaluate<'a, B: Proposer>(
    lex: lueying_core::v1::channel::Lexicon<'a>,
    brain: B,
    cases: &[CaseRow],
    shard_at: u64,
    shard_total: u64,
) -> Vec<Value> {
    let assets = Assets {
        digest: [0; 32],
        brain: brain.contract(),
    };
    let engine = CandidateEngine::new(lex, brain, Settings::default());
    let mut rows = Vec::new();
    for case in cases {
        if shard_of(&case.case_ref, shard_total) != shard_at {
            continue;
        }
        engine.clear();
        let mut scratch = Scratch(Vec::new());
        let raw = case.raw.as_str();
        let target = case.expected.as_str();
        let q = make_query(raw, &assets);
        let page = engine.solve(q, &mut scratch, None);
        let whole = |display: &str| display == target;
        let rank = page
            .items()
            .iter()
            .position(|a| a.rest(raw) == Some("") && whole(&a.display));
        let first_rank = page
            .first_window()
            .iter()
            .position(|a| a.rest(raw) == Some("") && whole(&a.display));
        let longs_first = page
            .first_window()
            .iter()
            .filter(|a| visible(&a.display) > 2)
            .count();
        let longs_page = page
            .items()
            .iter()
            .filter(|a| visible(&a.display) > 2)
            .count();
        let window_size = page.first_window().len();

        // clean_eval eval two-step loop, with the first-step cut rule
        // replaced by TWO_STEP_RULE (see module docs).
        let mut rest = raw;
        let mut left = String::new();
        let mut steps = 0u32;
        let mut current = page.clone();
        if target.chars().count() > 2 {
            while !rest.is_empty() && steps < 16 {
                let gold = &target[left.len()..];
                let picked = current
                    .first_window()
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| {
                        gold.starts_with(&*a.display)
                            && a.rest(rest).is_some_and(|v| v.len() < rest.len())
                            && (steps != 0 || visible(&a.display) == 2)
                    })
                    .max_by_key(|(_, a)| a.display.len())
                    .map(|(index, a)| (index, a.display.clone(), a.rest(rest).unwrap().len()));
                let Some((_, display, rest_len)) = picked else {
                    break;
                };
                left.push_str(&display);
                steps += 1;
                rest = &rest[rest.len() - rest_len..];
                if rest.is_empty() {
                    break;
                }
                let mut next = make_query(rest, &assets);
                next.context.left = &left;
                scratch.0.clear();
                current = engine.solve(next, &mut scratch, None);
            }
        }
        let two_step = steps > 0;
        let finished = rest.is_empty() && left == target;
        rows.push(json!({
            "case_ref": case.case_ref,
            "category": case.category,
            "rank": rank,
            "first_rank": first_rank,
            "longs_first": longs_first,
            "longs_page": longs_page,
            "two_step": two_step,
            "finished": finished,
            "window_size": window_size,
            "target_chars": target.chars().count(),
        }));
    }
    rows
}

fn run() -> Result<(), String> {
    let mut assets_dir: Option<PathBuf> = None;
    let mut key_hex: Option<String> = None;
    let mut corpus_paths: Vec<PathBuf> = Vec::new();
    let mut shard: Option<(u64, u64)> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut limit: Option<u64> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut take = |flag: &str| -> Result<String, String> {
            args.next().ok_or_else(|| format!("{flag} expects a value"))
        };
        match arg.as_str() {
            "--assets" => assets_dir = Some(PathBuf::from(take("--assets")?)),
            "--key" => key_hex = Some(take("--key")?),
            "--corpus" => corpus_paths.push(PathBuf::from(take("--corpus")?)),
            "--shard" => {
                let value = take("--shard")?;
                let (at, total) = value
                    .split_once('/')
                    .ok_or_else(|| format!("--shard expects I/N, got {value}"))?;
                let at: u64 = at
                    .parse()
                    .map_err(|_| format!("--shard index invalid: {value}"))?;
                let total: u64 = total
                    .parse()
                    .map_err(|_| format!("--shard total invalid: {value}"))?;
                if total == 0 || at >= total {
                    return err(format!("--shard out of range: {value}"));
                }
                shard = Some((at, total));
            }
            "--out" => out_path = Some(PathBuf::from(take("--out")?)),
            "--limit" => {
                let value = take("--limit")?;
                limit = Some(
                    value
                        .parse()
                        .map_err(|_| format!("--limit invalid: {value}"))?,
                );
            }
            other => return err(format!("unknown argument: {other}")),
        }
    }
    let assets_dir = assets_dir.ok_or("--assets is required")?;
    if corpus_paths.is_empty() {
        return err("--corpus is required at least once".into());
    }
    let (shard_at, shard_total) = shard.ok_or("--shard is required")?;
    let out_path = out_path.ok_or("--out is required")?;

    let gen_name = assets_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("assets dir must end with the generation directory name")?
        .to_string();
    let gen_id: u64 = gen_name
        .parse()
        .map_err(|_| format!("assets dir name is not a decimal generation id: {gen_name}"))?;
    if gen_id == 0 || gen_id.to_string() != gen_name {
        return err(format!(
            "assets dir name is not a canonical generation id: {gen_name}"
        ));
    }

    let manifest_raw = std::fs::read(assets_dir.join("manifest.json"))
        .map_err(|e| format!("read manifest.json: {e}"))?;
    let manifest = match &key_hex {
        Some(key_text) => {
            let key = public_key(key_text)?;
            let sig = std::fs::read(assets_dir.join("manifest.sig"))
                .map_err(|e| format!("read manifest.sig (required with --key): {e}"))?;
            Manifest::release(&manifest_raw, &sig, key).map_err(String::from)
        }
        None => Manifest::unsigned_candidate(&assets_dir, &manifest_raw),
    }
    .map_err(|e| format!("manifest verification failed: {e}"))?;
    manifest
        .check_directory(&gen_name)
        .map_err(|e| format!("generation directory check failed: {e}"))?;
    let base =
        std::fs::read(assets_dir.join("base.lyb")).map_err(|e| format!("read base.lyb: {e}"))?;
    let language = std::fs::read(assets_dir.join("language.lym"))
        .map_err(|e| format!("read language.lym: {e}"))?;
    let generation: Generation = manifest
        .load(&base, &language)
        .map_err(|e| format!("generation load failed: {e}"))?;
    let Generation {
        lex,
        brain,
        digests,
    } = generation;

    let mut corpora: Vec<CorpusInfo> = Vec::new();
    let mut cases: Vec<CaseRow> = Vec::new();
    for path in &corpus_paths {
        let shown = path.to_string_lossy().into_owned();
        let lowered = shown.to_lowercase();
        if lowered.contains("sealed_blind") || lowered.contains("hold") {
            return err(format!("refusing sealed/hold corpus path: {shown}"));
        }
        let bytes = std::fs::read(path).map_err(|e| format!("read corpus {shown}: {e}"))?;
        let corpus_sha = hex(&sha(&bytes));
        let text = String::from_utf8(bytes)
            .map_err(|e| format!("corpus {shown} is not valid UTF-8: {e}"))?;
        let basename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| shown.clone());
        let mut count: u64 = 0;
        for (index, line) in text.lines().enumerate() {
            let line_no = (index + 1) as u64;
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 4 {
                return err(format!(
                    "{shown}:{line_no}: expected at least 4 TSV columns"
                ));
            }
            let raw = fields[2];
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'') {
                return err(format!(
                    "{shown}:{line_no}: raw is not lowercase pinyin: {raw:?}"
                ));
            }
            if fields[3].is_empty() {
                return err(format!("{shown}:{line_no}: expected text is empty"));
            }
            count += 1;
            cases.push(CaseRow {
                case_ref: format!("{basename}#{line_no}"),
                category: fields[0].to_string(),
                raw: raw.to_string(),
                expected: fields[3].to_string(),
            });
        }
        corpora.push(CorpusInfo {
            path: shown,
            sha256: corpus_sha,
            rows: count,
        });
    }
    let suite_rows: u64 = corpora.iter().map(|c| c.rows).sum();
    if let Some(k) = limit {
        cases.truncate(k as usize);
    }

    let binary_sha256 = std::env::current_exe()
        .ok()
        .and_then(|exe| std::fs::read(exe).ok())
        .map(|bytes| hex(&sha(&bytes)))
        .unwrap_or_default();

    let rows = match brain {
        LoadedBrain::Stat(b) => evaluate(lex, *b, &cases, shard_at, shard_total),
        LoadedBrain::Neural(b) => evaluate(lex, *b, &cases, shard_at, shard_total),
        LoadedBrain::Phrase(b) => evaluate(lex, *b, &cases, shard_at, shard_total),
    };

    let contract = json!({
        "eval_version": EVAL_VERSION,
        "tool_version": EVAL_VERSION,
        "two_step_rule": TWO_STEP_RULE,
        "manifest_sha256": hex(&sha(&manifest_raw)),
        "generation_id": gen_name,
        "base_sha256": hex(&digests[0]),
        "language_sha256": hex(&digests[1]),
        "corpus": corpora.iter().map(|c| json!({
            "path": c.path,
            "sha256": c.sha256,
            "rows": c.rows,
        })).collect::<Vec<_>>(),
        "binary_sha256": binary_sha256,
        "shard": format!("{shard_at}/{shard_total}"),
        "suite_rows": suite_rows,
    });
    let doc = json!({
        "schema": "v1-accuracy-partial-v1",
        "contract": contract,
        "rows": rows,
    });
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create output dir {}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    std::fs::write(&out_path, text).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    eprintln!(
        "v1-accuracy: shard {shard_at}/{shard_total} rows={} suite_rows={suite_rows} out={}",
        doc["rows"].as_array().map(|r| r.len()).unwrap_or(0),
        out_path.display()
    );
    let _ = Path::new("");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("v1-accuracy: error: {message}");
            ExitCode::FAILURE
        }
    }
}
