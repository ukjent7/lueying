use super::*;
use crate::v1::stage3::{assets, query};
use std::collections::HashSet;

fn event(intent: Intent) -> Event {
    Event {
        request: RequestId(0),
        vk: 0,
        scan: 0,
        modifiers: 0,
        repeat: 1,
        origin: Origin::Keyboard,
        intent,
    }
}
fn send(d: &mut Dispatcher, s: &mut Session, intent: Intent) -> Result<Effects, Stale> {
    d.enqueue(s, event(intent))?;
    d.next(s).unwrap()
}

#[test]
fn readings_empty_scroll_is_not_selectable_and_expires() {
    let mut s = Session::new(query("ni", &assets()).stamp).unwrap();
    let mut d = Dispatcher::default();
    send(&mut d, &mut s, Intent::Readings).unwrap();
    let mut page = project(s.stamp().clone(), [], &[]);
    page.next = Some(Cursor(42));
    s.install(page.clone()).unwrap();
    assert_eq!(s.reading_page(), Some(1));
    let forward = s.scroll(true).unwrap();
    let Intent::Scroll(ticket, _) = forward else {
        panic!()
    };
    assert_eq!(s.ticket(0), None);
    assert_eq!(send(&mut d, &mut s, Intent::Select(ticket)), Err(Stale));
    assert_eq!(send(&mut d, &mut s, forward.clone()), Ok(Effects::Edit));
    assert!(matches!(
        s.stamp().goal,
        Goal::Readings {
            after: Some(Cursor(42)),
            ..
        }
    ));
    assert_eq!(s.install(page.clone()), Err(Stale));
    s.install(project(s.stamp().clone(), [], &[])).unwrap();
    assert_eq!(s.reading_page(), Some(2));
    assert!(s.scroll(true).is_none());
    let back = s.scroll(false).unwrap();
    assert_eq!(send(&mut d, &mut s, back), Ok(Effects::Edit));
    s.install(page).unwrap();
    assert_eq!(s.reading_page(), Some(1));
    assert_eq!(send(&mut d, &mut s, forward), Err(Stale));
    let forward = s.scroll(true).unwrap();
    send(&mut d, &mut s, Intent::Cancel).unwrap();
    assert!(s.stamp().raw.is_empty());
    assert_eq!(send(&mut d, &mut s, forward), Err(Stale));
}

#[test]
#[ignore = "V1_BASE=/path/to/base.lyb"]
fn readings_installed_scroll() {
    use super::{brain_stat::StatBrain, channel::Lexicon, solver::CandidateEngine};
    let bytes = std::fs::read(std::env::var_os("V1_BASE").unwrap()).unwrap();
    let e = CandidateEngine::new(
        Lexicon::load(&bytes).unwrap(),
        StatBrain {
            lm: None,
            calibration: Default::default(),
        },
        Default::default(),
    );
    let assets = assets();
    let snapshot = profile::ProfileSnapshot::empty(
        profile::ProfileScope::Global,
        Revision(0),
        Epoch(0),
        Epoch(0),
    );
    let collect = |raw: &str| {
        let mut s = Session::new(query(raw, &assets).stamp).unwrap();
        let mut d = Dispatcher::default();
        let mut intent = Intent::Readings;
        let mut seen = HashSet::new();
        let mut cursors = HashSet::new();
        let mut empty = 0;
        for page in 1..=100_000 {
            if send(&mut d, &mut s, intent).unwrap() == Effects::Edit {
                let mut q = query(raw, &assets);
                q.stamp = s.stamp().clone();
                q.goal = q.stamp.goal.clone();
                let p = e.solve_snapshot(q, &snapshot, 0);
                if let Some(next) = p.next_reading() {
                    assert!(cursors.insert(next), "{raw} repeated cursor");
                    empty += usize::from(p.items().is_empty());
                }
                s.install(p).unwrap();
            }
            assert_eq!(s.reading_page(), Some(page));
            for (i, a) in s.window().zip(s.visible_actions()) {
                assert!(
                    seen.insert(a.display.to_string()),
                    "{raw} repeated {}",
                    a.display
                );
                let mut ev = event(Intent::Select(s.ticket(i).unwrap()));
                ev.request = s.next_request().unwrap();
                let Effects::Write(batch) = reduce(&s, ev, s.stamp().grant).unwrap().effects else {
                    panic!()
                };
                assert_eq!(batch.outputs()[0], a.display);
            }
            let Some(next) = s.scroll(true) else {
                eprintln!(
                    "{raw}: {} items, {} slices, {empty} nonterminal empty",
                    seen.len(),
                    cursors.len() + 1
                );
                // Compare every published slot with an independent traversal
                // using different scan boundaries, including the terminal tail.
                let mut q = query(raw, &assets);
                q.goal = Goal::Readings {
                    span: RawRange::new(raw, 0, raw.len()).unwrap(),
                    split: SplitConstraint::Any,
                    after: None,
                };
                q.stamp.goal = q.goal.clone();
                let mut after = None;
                let mut expected = HashSet::new();
                for _ in 0..=cursors.len() {
                    let slice = e.enumerate(&q, after, ScanLimit(509));
                    assert!(slice.scanned <= 509);
                    for a in slice.items.items() {
                        assert!(expected.insert(a.display.to_string()));
                    }
                    after = slice.next;
                    if after.is_none() {
                        break;
                    }
                }
                assert!(after.is_none());
                assert_eq!(seen, expected, "{raw} missing published slots");
                return seen;
            };
            intent = next;
        }
        panic!("unterminated readings for {raw}");
    };
    // Any also admits lu'e and nu'e; only the single-syllable sets are equivalent.
    let singles = |mut words: HashSet<String>| {
        words.retain(|w| w.chars().count() == 1);
        words
    };
    for (raw, word) in [
        ("yijinghuilailiao", "已经回来了"),
        ("younidi", "有你的"),
        ("xiangyubingsishimo", "项羽兵四十万"),
        ("lue", "略"),
        ("nue", "虐"),
        ("xian", "西安"),
    ] {
        let words = collect(raw);
        assert!(words.contains(word), "{raw} missing {word}");
        match raw {
            "lue" => assert_eq!(singles(words), singles(collect("lve"))),
            "nue" => assert_eq!(singles(words), singles(collect("nve"))),
            "xian" => assert!(collect("xi'an").is_subset(&words)),
            _ => {}
        }
    }
}
