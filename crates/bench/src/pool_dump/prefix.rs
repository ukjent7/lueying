//! Research-only initial-page layouts. All selections, including the remainder, use real keys.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lueying_core::module::{CandidateContext, Capability, Manifest, Module};
use lueying_core::{Candidate, Engine, Event, Key};
use lueying_dict::syllables::is_syllable;
use lueying_rerank::Rerank;
use serde_json::{Value, json};

use super::{Ctx, shared};

const PAGE: usize = 5;

fn cut(c: &Candidate) -> Option<usize> {
    Some(c.spans.get(c.consume.checked_sub(1)?)?.1)
}

fn clean(c: &Candidate) -> bool {
    !c.learned
        && !c.attested_context
        && !c.rejected
        && !c.no_learn
        && !c.quick
        && !c.pinned
        && !c.correction
        && !c.completion
        && !c.weaker_reading
        && !c.needs_clause_prefix
        && c.action.is_none()
}

fn prefix(key: &str, text: &[Candidate]) -> Option<usize> {
    if text.len() <= PAGE
        || text.iter().any(|c| c.quick || c.pinned)
        || !text[..PAGE].iter().all(|c| {
            clean(c) && c.full && c.words.len() >= 2 && (3..=5).contains(&c.text.chars().count())
        })
    {
        return None;
    }
    (PAGE..text.len().min(32)).find(|&i| {
        let c = &text[i];
        let Some(end) = cut(c) else { return false };
        clean(c)
            && !c.full
            && c.exact
            && c.trusted
            && c.edits == 0
            && c.freq > 0
            && c.words.len() == 1
            && c.text.chars().count() >= 2
            && end < key.len()
            && c.learn_key
                .as_ref()
                .is_some_and(|k| k.replace('\'', "") == key[..end].replace('\'', ""))
            && is_syllable(key[end..].trim_start_matches('\''))
            && !text[..PAGE].iter().any(|x| x.text == c.text)
    })
}

fn fork(text: &[Candidate], nominated: usize, support: usize) -> Option<usize> {
    let p = &text[nominated];
    if text[..3].iter().any(|c| c.text.starts_with(&p.text)) {
        return None;
    }
    let mut groups = BTreeMap::<(usize, &str), Vec<usize>>::new();
    for (i, c) in text[..PAGE].iter().enumerate() {
        let [left, right] = c.words.as_slice() else {
            continue;
        };
        if right.chars().count() < 2 || c.spans.len() != c.text.chars().count() {
            continue;
        }
        let Some((_, boundary)) = left
            .chars()
            .count()
            .checked_sub(1)
            .and_then(|j| c.spans.get(j))
        else {
            continue;
        };
        if *boundary < cut(p)? {
            groups.entry((*boundary, right)).or_default().push(i);
        }
    }
    groups
        .values()
        .filter(|ids| {
            ids.iter()
                .map(|&i| &text[i].words[0])
                .collect::<BTreeSet<_>>()
                .len()
                >= support
        })
        .flat_map(|ids| ids.iter().copied())
        .filter(|&i| i >= 3)
        .max()
}

fn moved(base: &[Candidate], at: usize, from: usize) -> Vec<Candidate> {
    let mut out = base.to_vec();
    let nominee = out.remove(from);
    let displaced = std::mem::replace(&mut out[at], nominee);
    out.insert(PAGE, displaced);
    out
}

struct RootPage {
    key: String,
    candidates: Vec<Candidate>,
}

impl Module for RootPage {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "bench.root-page",
            name: "Frozen first choice",
            version: "1",
            capabilities: &[Capability::Candidates],
            triggers: &[],
        }
    }
    fn candidates(&self, ctx: &CandidateContext<'_>, cands: &mut Vec<Candidate>) {
        if ctx.raw == self.key {
            // Restore the actual candidates captured at this stage, with spans and consume
            // intact. The module cannot run on a shorter remainder.
            assert_eq!(cands.len(), self.candidates.len());
            cands.clone_from(&self.candidates);
        }
    }
}

fn type_key(engine: &mut Engine, case: &shared::Case) {
    engine.set_context(case.context);
    for c in case.input.chars() {
        let key = if c == '\'' {
            Key::Punct(c)
        } else {
            Key::Letter(c)
        };
        assert!(
            engine.process(key).is_empty(),
            "unexpected commit typing {}",
            case.input
        );
    }
    assert_eq!(engine.composition().unwrap().raw, case.input);
    assert_eq!(engine.page_size(), PAGE);
}

fn press(engine: &mut Engine, i: usize) -> (String, String) {
    let raw = engine.composition().unwrap().raw.clone();
    let c = &engine.candidates_detailed()[i];
    let text = c.text.clone();
    let remaining = raw[cut(c).unwrap()..].trim_start_matches('\'').to_owned();
    assert_eq!(engine.page(), 0);
    for _ in 0..i / PAGE {
        assert!(engine.process(Key::PageDown).is_empty());
    }
    assert_eq!(engine.page(), i / PAGE);
    let events = engine.process(Key::Digit((1 + i % PAGE) as u8));
    assert_eq!(events, [Event::Commit(text.clone())]);
    assert_eq!(
        engine.composition().map(|c| c.raw.as_str()),
        (!remaining.is_empty()).then_some(remaining.as_str())
    );
    if let Some(comp) = engine.composition() {
        assert_eq!(comp.cursor, remaining.len());
    }
    (text, remaining)
}

struct Runner<'a> {
    ctx: &'a Ctx,
    case: &'a shared::Case<'a>,
    four: Rerank,
    five: Rerank,
}

impl Runner<'_> {
    fn settle(&mut self, engine: &mut Engine) {
        shared::apply_rerank(engine, &mut self.four, &mut self.five, "");
    }

    fn route(&mut self, page: &Arc<RootPage>, start: usize, settled: bool, memory: bool) -> Value {
        let modules = crate::builtins().as_ref().clone().register(page.clone());
        let mut engine = self.ctx.engine().with_modules(Arc::new(modules));
        engine.set_learning(memory); // Fresh, in-memory UserDict per route. Never imported or saved.
        type_key(&mut engine, self.case);
        let mut steps = Vec::new();
        let mut written = String::new();
        let mut tail = Vec::new();
        let mut i = start;
        let mut pages = 0;
        loop {
            let (piece, rem) = press(&mut engine, i);
            pages += i / PAGE;
            steps.push(json!({"rank": i + 1, "commit": piece, "raw": rem}));
            written.push_str(&piece);
            if rem.is_empty() {
                break;
            }
            if settled {
                self.settle(&mut engine);
            }
            if steps.len() == 1 {
                tail = engine
                    .candidates_detailed()
                    .iter()
                    .take(PAGE)
                    .map(|c| c.text.clone())
                    .collect();
            }
            let Some(rest) = self.case.expected.strip_prefix(&written) else {
                break;
            };
            let next = engine
                .candidates_detailed()
                .iter()
                .enumerate()
                .filter(|(_, c)| usable(c, rest))
                .max_by_key(|(j, c)| (c.text.chars().count(), std::cmp::Reverse(*j)));
            let Some((j, _)) = next else { break };
            i = j;
        }
        let done = written == self.case.expected && engine.composition().is_none();
        json!({"ok":done, "keys":pages+steps.len(), "steps":steps, "tail":tail})
    }
}

// Gold is used only by the simulated typist. A full pick cannot finish a proper text
// prefix and a partial pick cannot leave pending keystrokes after the entire gold.
fn usable(c: &Candidate, rest: &str) -> bool {
    c.action.is_none()
        && !c.quick
        && !c.no_learn
        && !c.text.is_empty()
        && rest.starts_with(&c.text)
        && c.full == (rest == c.text)
}

fn signature(cands: &[Candidate]) -> Vec<(&str, Option<usize>)> {
    let mut ids: Vec<_> = cands.iter().map(|c| (c.text.as_str(), cut(c))).collect();
    ids.sort_unstable();
    ids
}

impl Runner<'_> {
    fn stage(&mut self, base: &[Candidate], settled: bool) -> Value {
        let first: Vec<_> = base
            .iter()
            .filter(|c| !c.no_learn && !c.quick)
            .take(PAGE)
            .map(|c| &c.text)
            .collect();
        let Some(p) = self
            .case
            .context
            .is_empty()
            .then(|| prefix(self.case.input, base))
            .flatten()
        else {
            return json!({"base":first});
        };
        let mut arms = BTreeMap::from([
            ("base", None),
            ("fifth", Some(4)),
            ("fork3", fork(base, p, 3)),
            ("fork4", fork(base, p, 4)),
        ]);
        let mut layouts = BTreeMap::new();
        for victim in arms.values().copied().collect::<BTreeSet<_>>() {
            let candidates = victim.map_or_else(|| base.to_vec(), |v| moved(base, v, p));
            assert_eq!(signature(&candidates), signature(base));
            assert_eq!(candidates[0].text, base[0].text);
            let page = Arc::new(RootPage {
                key: self.case.input.to_string(),
                candidates,
            });
            let invited = victim.unwrap_or(p);
            let mut starts: BTreeSet<usize> = page
                .candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| usable(c, self.case.expected))
                .map(|(i, _)| i)
                .collect();
            starts.insert(invited);
            let routes: Vec<_> = starts
                .into_iter()
                .map(|i| self.route(&page, i, settled, false))
                .collect();
            let v = json!({"routes":routes, "before_rank":p + 1, "at":invited + 1,
                "page": page.candidates.iter().take(PAGE).map(|c| &c.text).collect::<Vec<_>>()});
            layouts.insert(
                victim.map_or("base".to_string(), |i| (i + 1).to_string()),
                v,
            );
        }
        let memory = if settled && self.case.expected == "候选窗" {
            let page = Arc::new(RootPage {
                key: self.case.input.to_string(),
                candidates: base.to_vec(),
            });
            Some(self.route(&page, p, true, true))
        } else {
            None
        };
        json!({"base":first,"prefix":base[p].text,"arms":std::mem::take(&mut arms),
               "layouts":layouts,"scratch_memory":memory})
    }
}

pub(super) fn capture(ctx: &Ctx, case: &shared::Case) -> Value {
    let mut engine = ctx.engine();
    type_key(&mut engine, case);
    let mut runner = Runner {
        ctx,
        case,
        four: Rerank::new(&ctx.models.four),
        five: Rerank::new(&ctx.models.five),
    };
    let immediate = runner.stage(engine.candidates_detailed(), false);
    runner.settle(&mut engine);
    let settled = runner.stage(engine.candidates_detailed(), true);
    json!({"id":case.category,"key":case.input,"gold":case.expected,"ctx":case.context,
           "engine":immediate,"settled":settled})
}

// Inventory both physical pages without consulting the evaluation target. Keep the
// raw physical rank: protected/ASCII results still cost a slot even when ineligible.
pub(super) fn endings(ctx: &Ctx, case: &shared::Case) -> Value {
    assert!(case.context.is_empty());
    let mut runner = Runner {
        ctx,
        case,
        four: Rerank::new(&ctx.models.four),
        five: Rerank::new(&ctx.models.five),
    };
    let mut root = ctx.engine();
    type_key(&mut root, case);
    let mut results = Vec::new();
    for settled in [false, true] {
        if settled {
            runner.settle(&mut root);
        }
        let pool = root.candidates_detailed();
        let Some(p) = prefix(case.input, pool).filter(|&p| pool[p].text == case.expected) else {
            results.push(Value::Null);
            continue;
        };
        let produce = |runner: &mut Runner| {
            let mut e = ctx.engine();
            type_key(&mut e, case);
            // The root reranker may move full candidates, never the consumed prefix.
            let index = e
                .candidates_detailed()
                .iter()
                .position(|c| {
                    !c.full
                        && c.text == pool[p].text
                        && c.spans == pool[p].spans
                        && c.consume == pool[p].consume
                })
                .unwrap();
            let (piece, rem) = press(&mut e, index);
            assert_eq!(piece, pool[p].text);
            if settled {
                runner.settle(&mut e);
            }
            (e, rem)
        };
        let (e, rem) = produce(&mut runner);
        let tail = e.candidates_detailed();
        let mut picks = Vec::new();
        for (i, c) in tail.iter().take(2 * PAGE).enumerate() {
            if !clean(c)
                || !c.full
                || c.edits > 1
                || cut(c) != Some(rem.len())
                || c.text.chars().count() != 1
                || !c
                    .text
                    .chars()
                    .all(|ch| matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'))
            {
                continue;
            }
            let (mut verify, _) = produce(&mut runner);
            let (piece, left) = press(&mut verify, i);
            assert_eq!(piece, c.text);
            assert!(left.is_empty() && verify.composition().is_none());
            let term = format!("{}{}", case.expected, piece);
            let direct = pool.iter().position(|v| {
                v.full
                    && !v.quick
                    && !v.no_learn
                    && v.action.is_none()
                    && cut(v) == Some(case.input.len())
                    && v.text == term
            });
            picks
                .push(json!({"text":term,"rank":i+1,"exact":c.exact,"direct":direct.map(|j| j+1)}));
        }
        let first: Vec<_> = tail.iter().take(PAGE).map(|c| &c.text).collect();
        results.push(json!({"raw":rem,"first":first,"picks":picks,"at":p+1}));
    }
    json!({"key":case.input,"prefix":case.expected,"engine":results[0],"settled":results[1]})
}
