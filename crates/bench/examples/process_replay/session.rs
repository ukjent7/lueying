//! Translate protocol keys to public intents. Session owns all edits and navigation.
use super::*;
use lueying_core::v1::{
    brain_stat::StatBrain,
    profile::{LanguageTag, ManualKind, ManualRecord, PrivacyState, ProfileScope},
    solver::CandidateEngine,
    *,
};

type Engine<'a> = CandidateEngine<'a, StatBrain<'a>>;

fn intent(s: &Session, key: K) -> Option<Intent> {
    let st = s.stamp();
    let cursor = st.cursor;
    let len = st.raw.len();
    // Mirror the service visible anchor while paging away from the highlight.
    let window = s.window();
    let visible = s
        .highlight()
        .filter(|h| window.contains(h))
        .unwrap_or(window.start);
    Some(match key {
        K::Letter(c) | K::Punct(c) => Intent::Type(c),
        K::SegmentBackspace => Intent::SegmentBackspace,
        K::SegmentDelete => Intent::SegmentDelete,
        K::SegmentLeft => Intent::SegmentLeft,
        K::SegmentRight => Intent::SegmentRight,
        K::Backspace => Intent::Backspace,
        K::Delete => Intent::Delete,
        K::Left => Intent::Move(cursor.saturating_sub(1)),
        K::Right => Intent::Move((cursor + 1).min(len)),
        K::Home => Intent::Move(0),
        K::End => Intent::Move(len),
        K::Esc if len > 0 => Intent::Cancel,
        K::Enter if len > 0 => Intent::Literal,
        K::Tab if len > 0 && st.goal == Goal::Compose => Intent::Readings,
        K::PageDown | K::Tab => s.scroll(true)?,
        K::PageUp => s.scroll(false)?,
        K::Down => Intent::View(s.ticket(visible + 1)?),
        K::Up => Intent::View(s.ticket(visible.checked_sub(1)?)?),
        K::Space => Intent::Select(s.ticket(visible)?),
        K::Digit(n @ 1..=9) => Intent::Select(s.ticket(s.window().start + n as usize - 1)?),
        _ => return None,
    })
}

fn dispatch(s: &mut Session, d: &mut Dispatcher, action: Option<Intent>) -> Result<Effects> {
    let Some(intent) = action else {
        return Ok(Effects::Passthrough);
    };
    let event = Event {
        request: s.next_request().ok_or("request overflow")?,
        vk: 0,
        scan: 0,
        modifiers: 0,
        repeat: 1,
        origin: Origin::Keyboard,
        intent,
    };
    let plan = d.test(s, event.clone()).map_err(|_| "test rejected")?;
    d.accept(s, plan.token, &event)
        .map_err(|_| "stale acceptance".into())
}

fn texts(actions: &[Action]) -> Vec<&str> {
    actions.iter().map(|a| a.display.as_ref()).collect()
}
fn pins(s: &Session) -> Vec<(usize, String, u32)> {
    s.window()
        .zip(s.visible_actions())
        .filter_map(|(n, a)| Some((n, a.display.to_string(), a.flags.pin?)))
        .collect()
}

pub(super) fn run(e: &Engine, assets: &Assets, c: &Case, t: &mut Trace) -> Result<()> {
    let i = &c.initial;
    let mut st = InputStamp {
        raw: i.raw.as_str().into(),
        cursor: i.cursor,
        grant: i.access(),
        scheme: SchemeId(i.scheme),
        assets: assets.digest,
        ..Default::default()
    };
    let mut writer = profile::ProfileWriter::new(&st);
    if let Some([key, text]) = &i.pin {
        writer
            .upsert_manual(ManualRecord {
                canonical_key: key.clone(),
                canonical_text: text.clone(),
                language: LanguageTag::Chinese,
                layout: None,
                scope: ProfileScope::Global,
                kind: ManualKind::Pin { order: 0 },
                stable_order: 1,
                deletion_epoch: Epoch(1),
            })
            .map_err(|_| "invalid manual pin")?;
    }
    let snap = writer.project(ProfileScope::Global, st.grant, PrivacyState::Normal);
    st.profile_revision = writer.revision();
    st.deletion = writer.deletion_watermark();
    let solve = |st: &InputStamp| {
        let q = Query {
            raw: &st.raw,
            cursor: RawPos::new(&st.raw, st.cursor).unwrap(),
            goal: st.goal.clone(),
            scheme: st.scheme,
            context: AuthorizedContext {
                left: if st.grant.context { &i.left } else { "" },
                right: if st.grant.context { &i.right } else { "" },
            },
            options: &Options { digest: st.options },
            grant: st.grant,
            assets,
            profile: snap.contract_view(),
            stamp: st.clone(),
        };
        e.solve_snapshot(q, &snap, 100)
    };
    let mut s = Session::new(st).map_err(|_| "invalid stamp")?;
    let mut d = Dispatcher::default();
    e.clear();
    if !i.raw.is_empty() {
        s.install(solve(s.stamp())).map_err(|_| "initial install")?
    }
    let mut locked = vec![];
    let mut before = None;
    for step in &c.steps {
        let mut commits = vec![];
        let mut pass = false;
        let keys = if matches!(step, Step::Pick { .. }) {
            vec![K::Space]
        } else {
            step.keys()?
        };
        for key in keys {
            let action = if let Step::Pick { index } = step {
                s.window()
                    .nth(*index)
                    .and_then(|n| s.ticket(n))
                    .map(Intent::Select)
            } else {
                intent(&s, key)
            };
            if key == K::PageDown
                && let Some([_, pinned]) = &i.pin
            {
                locked = pins(&s);
                t.check(
                    locked.iter().any(|(_, text, _)| text == pinned),
                    "personal pin absent before paging",
                );
                t.probes.push(json!({"before":locked}));
            }
            if key == K::PageDown {
                before = Some((s.stamp().clone(), s.visible_actions().to_vec()))
            }
            let effect = dispatch(&mut s, &mut d, action)?;
            pass = matches!(effect, Effects::Passthrough);
            if let Effects::Write(batch) = &effect {
                commits.extend(batch.outputs().iter().map(ToString::to_string));
                // Mirror a host without range proof. No learning or document acknowledgement.
                s.reset(s.stamp().clone()).map_err(|_| "reset")?;
            }
            if matches!(effect, Effects::Edit | Effects::Write(_)) && !s.stamp().raw.is_empty() {
                let page = solve(s.stamp());
                if c.tagged("cold") {
                    e.clear();
                    let cold = solve(s.stamp());
                    let signature = |p: &FrozenPage| {
                        p.items()
                            .iter()
                            .map(|a| (a.display.clone(), a.cut()))
                            .collect::<Vec<_>>()
                    };
                    t.check(
                        signature(&page) == signature(&cold),
                        "cold page text/cut changed",
                    );
                }
                s.install(page).map_err(|_| "page install")?;
            }
            if key == K::PageUp {
                if let Some((stamp, items)) = before.take() {
                    t.check(
                        &stamp == s.stamp() && items == s.visible_actions(),
                        "stamp or actions changed on return",
                    )
                }
                if i.pin.is_some() {
                    t.check(
                        !locked.is_empty() && pins(&s) == locked,
                        "pin identity or rank changed",
                    );
                    t.probes.push(json!({"after":pins(&s)}));
                }
            }
        }
        let st = s.stamp();
        let items = texts(s.visible_actions());
        let page = s
            .reading_page()
            .map(|n| n - 1)
            .unwrap_or_else(|| s.window().start.div_ceil(5));
        let paging = s.reading_page().is_some()
            || matches!(step, Step::Key{key,..} if key=="page_up" || key=="page_down");
        t.frames.push(json!({
            "raw": &*st.raw,
            "cursor": st.cursor,
            "commits": commits,
            "passthrough": pass,
            "goal": if st.goal==Goal::Compose {"compose"} else {"readings"},
            "window": items,
            "highlight": s.highlight(),
            "page": paging.then(|| json!({"index":page,"items":items})),
        }));
    }
    Ok(())
}
