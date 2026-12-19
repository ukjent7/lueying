use lueying_dict::v1::*;
use std::{collections::BTreeSet, io::Read};
fn h(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
fn u(b: &[u8], i: usize) -> usize {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize
}
fn parity(m: Language, b: &[u8]) {
    let n = u(b, 0);
    let e = u(b, 4);
    let p = 8 + 65537 * 4;
    let a = p + 12 * (n + 1);
    assert_eq!(b.len(), a + 3 * e);
    assert_eq!(u(b, p + 12 * n + 8), e);
    let mut sample = 0;
    let mut seed = 42u64;
    for t in 0..65536 {
        for i in u(b, 8 + 4 * t)..u(b, 12 + 4 * t) {
            let off = p + 12 * i;
            let key = (u64::from_le_bytes(b[off..off + 8].try_into().unwrap()) << 16) | t as u64;
            let back = h(b, off + 6) as i16;
            let r = u(b, off + 8)..u(b, off + 20);
            assert_eq!(m.lookup(key, 0), Some((back, None)));
            for j in r {
                let token = h(b, a + 2 * j);
                let q = -32 * (b[a + 2 * e + j] as i16);
                assert_eq!(m.lookup(key, token), Some((back, Some(q))), "{i}/{j}");
            }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            if i % 127 == 0 || i == n - 1 {
                for token in [1, 65535, 19968 + (seed >> 52) as u16] {
                    let mut score = -10240;
                    for depth in 0..=4 {
                        if depth > 0 && key >> (16 * (depth - 1)) == 0 {
                            break;
                        }
                        let k = if depth == 0 {
                            0
                        } else {
                            key & (u64::MAX >> (64 - depth * 16))
                        };
                        let idx = 8 + 4 * k as u16 as usize;
                        let mut r = u(b, idx)..u(b, idx + 4);
                        if let Some(row) = r.find(|&j| {
                            u64::from_le_bytes(b[p + 12 * j..p + 12 * j + 8].try_into().unwrap())
                                << 16
                                == k & !65535
                        }) {
                            let x = p + 12 * row;
                            if let Some(j) =
                                (u(b, x + 8)..u(b, x + 20)).find(|&j| h(b, a + 2 * j) == token)
                            {
                                score = -32 * b[a + 2 * e + j] as i32
                            } else if depth > 0 {
                                score += h(b, x + 6) as i16 as i32
                            }
                        }
                    }
                    assert_eq!(m.score(key, token), score);
                    sample += 1;
                }
            }
        }
    }
    println!(r#"{{"rows":{n},"arcs":{e},"scores":{sample}}}"#);
}
fn exhaustive(m: ReadingIndex, oracle: &str) {
    let mut pages = 0;
    let mut queries = 0;
    let mut empty = 0;
    for line in oracle.lines() {
        let mut fields = line.split('\t');
        let key = fields.next().unwrap();
        let first = fields.next().unwrap();
        let expected: BTreeSet<_> = fields.collect();
        let q = m.query(7, 0..key.len(), key).unwrap();
        let mut baseline = None;
        for (scans, items) in [(1, 1), (64, 12), (10000, 3)] {
            let mut c = None;
            let mut all = vec![];
            loop {
                let page = || {
                    m.enumerate(&q, c.as_ref(), ScanLimit { scans, items })
                        .unwrap()
                };
                let p = page();
                assert_eq!(p, page());
                pages += 1;
                assert!(p.scanned <= scans && p.items.len() <= items);
                all.extend_from_slice(&p.items);
                if p.next.is_none() {
                    break;
                }
                if p.items.is_empty() {
                    empty += 1
                }
                assert!(p.scanned > 0 && p.next != c);
                if c.is_none() {
                    let stale = m.query(8, 0..key.len(), key).unwrap();
                    assert_eq!(
                        m.enumerate(&stale, p.next.as_ref(), ScanLimit { scans, items }),
                        Err("Stale")
                    );
                }
                c = p.next;
            }
            let got: BTreeSet<_> = all.iter().map(|x| x.0).collect();
            assert_eq!(got.len(), all.len());
            assert_eq!(expected, got, "{key}");
            if let Some(v) = &baseline {
                assert_eq!(&all, v)
            }
            assert!(all.windows(2).all(|w| w[0].1 <= w[1].1));
            assert_eq!(
                all.iter().find(|x| x.1 == 0).map_or("-", |x| x.0),
                first,
                "{key}"
            );
            let at = |s| all.iter().position(|x| x.0 == s).unwrap();
            match key {
                "jiaose" | "jiao'se" => {
                    let i = at("角色");
                    assert!(i < 5 && all[i].1 == 1)
                }
                "yin'xing" => {
                    assert_eq!(all[at("银行")].1, 1);
                    assert!(at("银杏") < at("银行"));
                    assert_eq!(all[0].1, 0)
                }
                "gu'lu" => assert_eq!(all[at("角角")].1, 2),
                "lao" => assert!(!got.contains("乐")),
                "chi" => assert_eq!(all[at("她")].1, 2),
                "zhei'ge" => assert_eq!(all[at("这个")].1, 0),
                _ => {}
            }
            baseline = Some(all);
        }
        queries += 1;
    }
    let mut state = ConflictState::default();
    assert!(!m.advance(&mut state, '银', m.syllable("yin").unwrap()));
    assert!(m.advance(&mut state, '行', m.syllable("xing").unwrap()));
    assert!(empty > 0 && queries > 10);
    println!(r#"{{"queries":{queries},"pages":{pages},"empty_progress":{empty}}}"#);
}
fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap();
    let mut b = vec![];
    std::io::stdin().read_to_end(&mut b).unwrap();
    let result = match mode.as_str() {
        "base" => ReadingIndex::parse(&b).map(|_| ()),
        "language" => Language::parse(&b).map(|_| ()),
        "probe" => Language::parse(&b).map(|m| {
            assert!(m.probe(1, 42));
            assert!(!m.probe(0, 42));
            assert!(!m.probe(1, 41));
        }),
        "parity" => {
            Language::parse(&b).map(|m| parity(m, &std::fs::read(args.next().unwrap()).unwrap()))
        }
        "exhaustive" => ReadingIndex::parse(&b).map(|m| {
            assert_eq!(
                m.audit(&std::fs::read_to_string(args.next().unwrap()).unwrap())
                    .unwrap(),
                (611529, 1614279)
            );
            let vectors = std::fs::read_to_string(args.next().unwrap()).unwrap();
            let mut layout_names = BTreeSet::new();
            for line in vectors.lines().skip(1) {
                let mut fields = line.split('\t');
                let layout = fields.next().unwrap();
                layout_names.insert(layout);
                let keys = fields.next().unwrap().as_bytes().try_into().unwrap();
                let id = m.syllable(fields.next().unwrap()).unwrap();
                assert_eq!(m.pair(layout_names.len() as u8 - 1, keys), Some(id));
            }
            assert_eq!(layout_names.len(), 4);
            exhaustive(m, &std::fs::read_to_string(args.next().unwrap()).unwrap())
        }),
        _ => Err("mode"),
    };
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1)
    }
}
