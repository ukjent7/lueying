//! Whole-entry recall: a displayed prefix is not a one-pick hit for the entire target.

use lueying_core::{CivilTime, Engine, Event, Key};
use lueying_rerank::Rerank;
use serde_json::{Value, json};

use super::{Ctx, shared};

fn typed(ctx: &Ctx, case: &shared::Case) -> Engine {
    let mut e = ctx.engine();
    e.set_now(CivilTime {
        year: 2025,
        month: 1,
        day: 6,
        hour: 12,
        minute: 0,
        second: 0,
        weekday: 1,
    });
    e.set_context(case.context);
    for ch in case.input.chars() {
        let key = if ch == '\'' {
            Key::Punct(ch)
        } else {
            Key::Letter(ch)
        };
        e.process(key);
    }
    e
}

fn frame(e: &Engine, case: &shared::Case) -> Value {
    let pool = e.candidates_detailed();
    let full = |c: &lueying_core::Candidate| {
        c.full
            && c.action.is_none()
            && !c.quick
            && !c.no_learn
            && c.consume
                .checked_sub(1)
                .and_then(|i| c.spans.get(i))
                .is_some_and(|span| span.1 == case.input.len())
    };
    let page: Vec<_> = pool.iter().take(5).map(|c| json!({"t":c.text,"w":c.words,"full":full(c),
        "exact":c.exact,"freq":c.freq,"protected":c.no_learn || c.quick || c.learned || c.pinned
            || c.correction || c.completion || c.weaker_reading || c.needs_clause_prefix || c.attested_context})).collect();
    let visible: Vec<_> = pool
        .iter()
        .filter(|c| !c.quick && !c.no_learn)
        .take(5)
        .map(|c| &c.text)
        .collect();
    let at = pool.iter().position(|c| c.text == case.expected && full(c));
    let match_info = at.map(|i| {
        let c = &pool[i];
        json!({"rank":i+1,"w":c.words,"exact":c.exact,"edits":c.edits,"freq":c.freq})
    });
    json!({"page":page,"visible":visible,"hit":match_info,"n":pool.len(),
           "fixed":pool.iter().any(|c| c.quick || c.pinned || c.learned || c.attested_context)})
}

fn check_pick(e: &mut Engine, hit: &Value, gold: &str) -> Option<usize> {
    let i = usize::try_from(hit["rank"].as_u64()?).unwrap() - 1;
    let ps = e.page_size();
    assert_eq!(ps, 5);
    for _ in 0..i / ps {
        assert!(e.process(Key::PageDown).is_empty());
    }
    assert_eq!(e.page(), i / ps);
    assert_eq!(
        e.process(Key::Digit((i % ps + 1) as u8)),
        [Event::Commit(gold.to_owned())]
    );
    assert!(e.composition().is_none());
    Some(i / ps + 1)
}

pub(super) fn capture(ctx: &Ctx, case: &shared::Case) -> Value {
    let mut e = typed(ctx, case);
    let mut first = frame(&e, case);
    let verify = !case.category.starts_with("nightly:");
    if verify && !first["hit"].is_null() {
        first["keys"] = json!(check_pick(
            &mut typed(ctx, case),
            &first["hit"],
            case.expected
        ));
    }
    shared::apply_rerank(
        &mut e,
        &mut Rerank::new(&ctx.models.four),
        &mut Rerank::new(&ctx.models.five),
        "",
    );
    let mut settled = frame(&e, case);
    if verify && !settled["hit"].is_null() {
        settled["keys"] = json!(check_pick(&mut e, &settled["hit"], case.expected));
    }
    json!({"cat":case.category,"key":case.input,"gold":case.expected,"engine":first,"settled":settled})
}
