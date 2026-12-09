//! `LY_EDITED_ALLOW` 的实验口径:默认关时必须与旧行为逐位相同。

use super::*;

fn fact(answers_key: bool, edited: bool, lexical_evidence: bool) -> Fact {
    Fact {
        answers_key,
        edited,
        lexical_evidence,
        ..Default::default()
    }
}

fn keyed(facts: &[Fact], allow: EditedAllow) -> Vec<bool> {
    same_reading_with(facts, allow)
        .iter()
        .map(|fact| fact.answers_key)
        .collect()
}

#[test]
fn default_gate_blocks_edited_challenger() {
    // 首位未改动且词典可证;挑战者是改动读法。默认只让前者留在比选集合里。
    let facts = [fact(true, false, true), fact(true, true, true)];
    assert_eq!(keyed(&facts, EditedAllow::None), vec![true, false]);
    assert_eq!(keyed(&facts, EditedAllow::All), vec![true, true]);
}

#[test]
fn edited_leader_keeps_every_challenger_eligible() {
    // 首位本身就是改动读法:旧行为把整池当手误现场,任何条件都不改变这一点。
    let facts = [fact(true, true, true), fact(true, true, false)];
    for allow in [
        EditedAllow::None,
        EditedAllow::Scope,
        EditedAllow::Evidenced,
    ] {
        assert_eq!(keyed(&facts, allow), vec![true, true]);
    }
}

#[test]
fn scope_opens_only_when_no_literal_reading_is_backed() {
    // 字面读法有词典证据 ⇒ 当干净输入,挡住改动读法。
    let clean = [fact(true, false, true), fact(true, true, true)];
    assert_eq!(keyed(&clean, EditedAllow::Scope), vec![true, false]);
    // 整池没有「未改动且词典可证」的读法 ⇒ 字面读不通,当作手误,放开。
    let typo = [fact(true, false, false), fact(true, true, true)];
    assert_eq!(keyed(&typo, EditedAllow::Scope), vec![true, true]);
}

#[test]
fn evidenced_opens_only_backed_corrections() {
    let facts = [
        fact(true, false, false),
        fact(true, true, true),
        fact(true, true, false),
    ];
    assert_eq!(
        keyed(&facts, EditedAllow::Evidenced),
        vec![true, true, false]
    );
}

#[test]
fn costly_opens_only_repairs_above_one_edit() {
    // 代价等于一次模糊音修正(ln 2)时仍算「近邻歧义」,挡住;更高才算字面读不通。
    let mut cheap = fact(true, true, false);
    cheap.channel = std::f32::consts::LN_2;
    let mut dear = fact(true, true, false);
    dear.channel = 2.8;
    let facts = [fact(true, false, false), cheap, dear];
    assert_eq!(keyed(&facts, EditedAllow::Costly), vec![true, false, true]);
}

#[test]
fn ineligible_candidates_stay_ineligible() {
    let facts = [fact(false, false, true), fact(false, true, true)];
    for allow in [EditedAllow::All, EditedAllow::Scope, EditedAllow::Evidenced] {
        assert_eq!(keyed(&facts, allow), vec![false, false]);
    }
}
