use super::{brain_stat::*, channel::*, solver::CandidateEngine, *};
use serde_json::json;
use std::{fs, time::Instant};
pub(super) fn query<'a>(raw: &'a str, assets: &'a Assets) -> Query<'a> {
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
fn small() -> CandidateEngine<'static, StatBrain<'static>> {
    let mut lex = Lexicon::small(&[("a", "啊"), ("ba", "吧"), ("ab", "甲")]);
    for l in 0..4 {
        lex.add_pair(l, *b"ab", 1 + l as u16 % 3);
        lex.add_pair(l, *b"ba", 2)
    }
    CandidateEngine::new(lex, stat(), Settings::default())
}
fn stat() -> StatBrain<'static> {
    StatBrain {
        lm: None,
        calibration: Default::default(),
    }
}
pub(super) fn assets() -> Assets {
    Assets {
        digest: [0; 32],
        brain: stat().contract(),
    }
}
fn metric(g: &str, v: serde_json::Value) {
    println!("STAGE3 {g} {v}")
}
#[test]
fn oracle() {
    let a = assets();
    let e = small();
    let mut cases = 0;
    let mut alignments = 0;
    for n in 0..=6 {
        for mut x in 0..3usize.pow(n) {
            let raw: String = (0..n)
                .map(|_| {
                    let c = ['a', 'b', '\''][x % 3];
                    x /= 3;
                    c
                })
                .collect();
            let q = query(&raw, &a);
            let expected = e.reference(&q);
            let actual = e.offline(&q, false, true);
            assert_eq!(expected, actual, "{raw}");
            // Compare even long paths that disappear in projection.
            let all = |oracle| {
                let mut paths = e.search(&q, &raw, "", false, oracle, solver::Ends::All);
                paths.sort_by_cached_key(|a| format!("{a:?}"));
                paths
            };
            let oracle = all(true);
            alignments += oracle.len();
            assert_eq!(oracle, all(false), "{raw}");
            cases += 1;
        }
    }
    assert_eq!(
        incremental::reusable("abcd", "abc", Dependency::RightKeys(2)),
        1
    );
    assert_eq!(
        incremental::reusable("abc", "abc", Dependency::WholeComposition),
        0
    );
    for (i, (x, y)) in [
        ("za", "zha"),
        ("lan", "nan"),
        ("fa", "ha"),
        ("ren", "len"),
        ("an", "ang"),
        ("en", "eng"),
        ("in", "ing"),
    ]
    .iter()
    .enumerate()
    {
        for j in 0..7 {
            let mut f = [false; 7];
            f[j] = true;
            assert_eq!(fuzzy(x, y, f), i == j)
        }
    }
    for (x, y) in [
        ("ni", "in"),
        ("nih", "ni"),
        ("ni", "nih"),
        ("nii", "ni"),
        ("bi", "ni"),
    ] {
        assert!(edit(x.as_bytes(), y.as_bytes()).is_some())
    }
    for n in [79, 80, 81] {
        let raw = "a".repeat(n);
        let q = query(&raw, &a);
        assert_eq!(e.literal_action(&q).is_some(), n <= 80);
        assert_eq!(e.offline(&q, false, true).items().is_empty(), n > 80)
    }
    for s in ["1.2.3.4", "a@b", "/tmp/x", "https://a", "foo_bar"] {
        assert!(literal(s))
    }
    let mut opt = Settings::default();
    opt.codes.insert('啊', "xy".into());
    opt.codes.insert('吧', "z".into());
    let engine = CandidateEngine::new(Lexicon::small(&[("a", "啊"), ("ba", "吧")]), stat(), opt);
    for s in ["aba`x", "aba`xy", "aba`xz", "aba`zx"] {
        let page = engine.offline(&query(s, &a), false, true);
        assert_eq!(
            page.items()
                .iter()
                .any(|x| &*x.display == "啊吧" && x.rest(s) == Some("")),
            !s.ends_with("zx")
        );
    }
    let mut q = query("a'ba", &a);
    q.goal = Goal::ToCut(RawPos::new(q.raw, 1).unwrap());
    q.stamp.goal = q.goal.clone();
    assert_eq!(e.offline(&q, false, true).rest(0), Some("ba"));
    let mut q = query("ab", &a);
    q.scheme = SchemeId(1);
    q.stamp.scheme = q.scheme;
    q.goal = Goal::ToCut(RawPos::new(q.raw, 1).unwrap());
    q.stamp.goal = q.goal.clone();
    assert!(e.offline(&q, false, true).items().is_empty());
    metric(
        "oracle",
        json!({"cases":cases,"alignments":alignments,"diff":0,"alphabet":"ab'","fuzzy_switch_checks":49}),
    )
}

#[test]
fn cold_check_repeats_the_production_traversal() {
    let assets = assets();
    let engine = small();
    for raw in ["a", "ab", "aba", "a'ba", "ababa", "baba"] {
        let q = query(raw, &assets);
        assert_eq!(
            engine.offline(&q, false, true),
            engine.cold_check(&q),
            "{raw}"
        );
    }
}
#[test]
fn calibration() {
    let mut b = stat();
    b.calibration.validated.insert(BucketId(320), [10000, 0, 0]);
    let e = CandidateEngine::new(Lexicon::small(&[("a", "甲")]), b, Default::default());
    let a = assets();
    let p = e.offline(&query("aaa", &a), false, true);
    assert_eq!(p.first_window()[0].quality.route, Route::Short);
    assert!(brain_neural::NeuralBrain::load(stat(), &[], 0).is_err());
    let mut top = p
        .items()
        .iter()
        .find(|a| a.quality.route == Route::PassLater)
        .unwrap()
        .clone();
    let weaker = top.clone();
    top.score += 1;
    top.quality.estimate = None;
    assert!(
        project(
            p.stamp().clone(),
            [top, weaker, p.first_window()[0].clone()],
            &[Threshold {
                bucket: BucketId(320),
                calibration: [0; 32],
                min_good: 9500,
                max_junk: 100
            }]
        )
        .items()
        .iter()
        .all(|a| a.quality.route == Route::Short)
    );
    let mut opt = Settings::default();
    for (pin, text) in ["甲乙丙", "生僻字"].into_iter().enumerate() {
        opt.bindings.push(Binding {
            profile: ProfileId(0),
            scope: Scope(0),
            revision: Revision(0),
            scheme: SchemeId(0),
            raw: "aa".into(),
            text: text.into(),
            pin: Some(pin as u32),
        });
    }
    let e = CandidateEngine::new(Lexicon::small(&[("a", "甲")]), stat(), opt);
    let mut q = query("aa", &a);
    q.grant.personal = true;
    q.stamp.grant = q.grant;
    q.profile.index = Some(&ProfileIndex { id: ProfileId(0) });
    let p = e.offline(&q, true, true);
    assert_eq!(p.items()[0].flags.pin, Some(0));
    assert!(!p.items()[0].flags.automatic);
    q.goal = Goal::Readings {
        span: RawRange::new("aa", 0, 2).unwrap(),
        split: SplitConstraint::Any,
        after: None,
    };
    q.stamp.goal = q.goal.clone();
    let ticket = e.enumerate(&q, None, ScanLimit(1)).next.unwrap();
    assert_eq!(
        &*e.enumerate(&q, Some(ticket), ScanLimit(1)).items.items()[0].display,
        "生僻字"
    );
    q.grant.personal = false;
    q.grant.epoch = Epoch(1);
    q.stamp.grant = q.grant;
    assert!(
        e.enumerate(&q, Some(ticket), ScanLimit(1))
            .items
            .items()
            .is_empty()
    );
    q.goal = Goal::Compose;
    q.stamp.goal = q.goal.clone();
    assert!(
        e.offline(&q, true, true)
            .items()
            .iter()
            .all(|a| a.flags.pin.is_none())
    );
}
#[test]
#[ignore = "stage3 runner"]
fn traces() {
    let n: usize = std::env::var("V1_TRACES").unwrap().parse().unwrap();
    let a = assets();
    let e = small();
    let full = small();
    full.scalar_check.set(true);
    let mut seed = 42u64;
    let mut rnd = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize
    };
    let mut ops = [0; 6];
    for t in 0..n {
        let mut s = "aba".to_string();
        let mut cursor = s.len();
        let mut epoch = 0;
        let mut layout = 0;
        e.clear();
        for step in 0..7 {
            let key = ['a', 'b', '\''][rnd() % 3];
            let op = rnd() % 6;
            ops[op] += 1;
            match op {
                0 => {
                    s.push(key);
                    cursor = s.len()
                }
                1 => {
                    s.pop();
                    cursor = cursor.min(s.len())
                }
                2 => {
                    cursor = rnd() % (s.len() + 1);
                    s.insert(cursor, key)
                }
                3 => cursor = rnd() % (s.len() + 1),
                4 => layout = rnd() % 5,
                _ => epoch += 1,
            }
            let mut q = query(&s, &a);
            q.stamp.cursor = cursor;
            q.cursor = RawPos::new(&s, cursor).unwrap();
            q.stamp.scheme = SchemeId(layout as u64);
            q.scheme = q.stamp.scheme;
            q.grant.epoch = Epoch(epoch);
            q.grant.context = epoch == 0;
            q.stamp.grant = q.grant;
            assert_eq!(
                e.offline(&q, true, true),
                full.offline(&q, false, true),
                "trace {t} step {step}"
            );
        }
    }
    assert!(e.reused.get() > 0);
    metric(
        "G4",
        json!({"traces":n,"edits":7*n,"ops":ops,"reused_columns":e.reused.get(),"differences":0}),
    )
}
#[test]
#[ignore = "requires stage2 assets"]
fn installed() {
    let path = std::path::PathBuf::from(std::env::var("V1_ASSETS").unwrap());
    let bytes = fs::read(path.join("base.lyb")).unwrap();
    let lm = fs::read(path.join("language.lym")).unwrap();
    let mut lex = Lexicon::load(&bytes).unwrap();
    let mut pairs = [0; 4];
    for (l, k, t) in lex.base.as_ref().unwrap().pairs() {
        let s = std::str::from_utf8(&k).unwrap();
        assert!(
            lex.sounds(s, l as u64 + 1, false, &Default::default())
                .iter()
                .any(|a| a.syl == t)
        );
        assert!(
            !lex.sounds(&s[..1], l as u64 + 1, true, &Default::default())
                .is_empty()
        );
        pairs[l as usize] += 1;
    }
    assert!(pairs.iter().all(|&n| n > 0));
    let a = assets();
    // The regular index is shared by sessions, but abbreviation evidence
    // must never bypass the automatic or learning restrictions.
    let cases = [
        ("jiao'se", "角色"),
        ("jiaose", "角色"),
        ("yin'xing", "银行"),
        ("zhei'ge", "这个"),
        ("chi", "她"),
    ];
    let mut first = vec![];
    let aliases = lex
        .words
        .iter()
        .filter(|x| word_src(x) == 2)
        .cloned()
        .collect::<Vec<_>>();
    lex.words.retain(|x| word_src(x) != 2);
    let mut e = CandidateEngine::new(lex, StatBrain::load(&lm).unwrap(), Default::default());
    for (s, _) in cases {
        let page = e.offline(&query(s, &a), false, true);
        first.push(page.items()[0].display.clone())
    }
    let added = aliases.len();
    assert!(added > 0);
    let initials = |engine: &CandidateEngine<'_, StatBrain<'_>>| {
        let raw = "zgrm";
        let q = query(raw, &a);
        // Inspect the actual admitted word. The diagnostic open page mixes
        // rejected competitors into the short queue and may truncate a
        // deferred word even when it is selectable on the gated first page.
        let page = engine.offline(&q, false, true);
        let phrase = page
            .items()
            .iter()
            .find(|x| &*x.display == "中国人民" && x.rest(raw) == Some(""))
            .unwrap();
        assert!(phrase.trusted_lexical_long());
        assert!(!phrase.flags.exact && !phrase.flags.automatic);
        assert!(phrase.learn.iter().all(|l| *l == LearnPolicy::None));
        (
            page.items()[0].display.clone(),
            engine.offline(&q, false, false).items()[0].display.clone(),
        )
    };
    let initial_top = initials(&e);
    e.restore(aliases);
    assert_eq!(initial_top, initials(&e));
    for raw in [
        "yinhang", "zhangda", "chongfu", "changdu", "zgrm", "wsm", "jiao'se",
    ] {
        e.clear();
        for j in 1..=raw.len() {
            let q = query(&raw[..j], &a);
            assert_eq!(e.offline(&q, true, true), e.cold_check(&q), "{raw} at {j}");
        }
    }
    for (i, (s, w)) in cases.iter().enumerate() {
        let mut q = query(s, &a);
        let p = e.offline(&q, false, true);
        println!(
            "{s} {:?}",
            p.first_window()
                .iter()
                .map(|x| (&x.display, x.alias()))
                .collect::<Vec<_>>()
        );
        assert_eq!(first[i], p.items()[0].display);
        assert!(!p.items()[0].alias());
        if i < 2 {
            assert!(
                p.first_window()
                    .iter()
                    .any(|a| &*a.display == *w && a.alias())
            )
        }
        if i == 2 {
            assert!(p.items().iter().all(|x| &*x.display != *w || x.alias()))
        }
        q.goal = Goal::Readings {
            span: RawRange::new(s, 0, s.len()).unwrap(),
            split: SplitConstraint::Any,
            after: None,
        };
        q.stamp.goal = q.goal.clone();
        let mut cursor = None;
        let mut found = false;
        loop {
            let page = e.enumerate(&q, cursor, ScanLimit(128));
            if page.items.items().iter().any(|a| &*a.display == *w) {
                found = true;
                break;
            }
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert!(found, "{s} {w}")
    }
    for (s, w) in [
        ("dakaiGitHubxiangmu", "打开GitHub项目"),
        ("AI", "AI"),
        ("C++", "C++"),
        ("Git", "GitHub"),
    ] {
        let page = e.offline(&query(s, &a), false, false);
        assert!(page.items().iter().any(|a| &*a.display == w), "{s}");
    }
    metric("G0", json!({"layout_pairs":pairs,"latin":4}));
    metric(
        "G1",
        json!({"cases":cases.len(),"added":added,"first_changes":0,"rescue_misses":0}),
    );
    if std::env::var_os("V1_EVAL").is_none() {
        return;
    }
    let samples = include_str!("../../../../dicts/eval-clean-extra.tsv");
    let tasks: Vec<_> = samples
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(s, w)| {
            !s.starts_with('#') && s.is_ascii() && w.chars().count() >= 3 && s.len() <= 80
        })
        .take(32)
        .collect();
    for gate in [false, true] {
        let mut times = vec![];
        let mut installed_checks = 0;
        let mut failures = vec![];
        let mut selections = 0;
        let (mut long, mut two, mut done, mut top5) = (0, 0, 0, 0);
        for &(s, w) in &tasks {
            e.clear();
            let mut last = None;
            for j in 1..=s.len() {
                let q = query(&s[..j], &a);
                let start = Instant::now();
                let p = e.offline(&q, true, gate);
                times.push(start.elapsed().as_micros() as u64);
                if gate {
                    // Full rebuild in a separate scratch context, outside the timer.
                    assert_eq!(p, e.cold_check(&q), "{s} key {j}");
                    installed_checks += 1;
                }
                last = Some(p)
            }
            let page = last.unwrap();
            long += page
                .items()
                .iter()
                .filter(|x| visible(&x.display) > 2)
                .count();
            top5 += usize::from(
                page.first_window()
                    .iter()
                    .any(|x| &*x.display == w && x.rest(s) == Some("")),
            );
            let mut rest = s;
            let mut gold = w;
            let mut steps = 0;
            let mut left = String::new();
            loop {
                let mut next = query(rest, &a);
                next.context.left = &left;
                let p = e.offline(&next, false, gate);
                let Some(act) = p.first_window().iter().find(|x| {
                    gold.starts_with(&*x.display)
                        && if steps == 0 {
                            visible(&x.display) == 2 && x.rest(rest) != Some("")
                        } else {
                            true
                        }
                }) else {
                    break;
                };
                if steps == 0 {
                    two += 1
                }
                let index = p.first_window().iter().position(|x| x == act).unwrap();
                select_checked(&p, index, rest);
                left.push_str(&act.display);
                selections += 1;
                steps += 1;
                gold = &gold[act.display.len()..];
                rest = act.rest(rest).unwrap();
                if rest.is_empty() {
                    if gold.is_empty() {
                        done += 1
                    }
                    break;
                }
            }
            if !rest.is_empty() || !gold.is_empty() {
                failures.push(s)
            }
        }
        times.sort_unstable();
        metric(
            if gate { "G3" } else { "G2" },
            json!({"installed_recompute_checks":installed_checks,"failed_completion":failures,"verified_selections":selections,"gate":gate,"tasks":tasks.len(),"long":long,"two":two,"completed":done,"top5":top5,"keys":times.len(),"p50_us":times[times.len()/2],"p99_us":times[times.len()*99/100]}),
        )
    }
}

// Process CPU in ns and current resident bytes. Run this test in isolation.
#[cfg(target_os = "linux")]
pub(super) fn usage() -> (u64, u64) {
    unsafe extern "C" {
        fn clock_gettime(id: i32, time: *mut i64) -> i32;
    }
    let mut t = [0i64; 2];
    // CLOCK_PROCESS_CPUTIME_ID, timespec on Linux x86_64.
    assert_eq!(unsafe { clock_gettime(2, t.as_mut_ptr()) }, 0);
    let s = fs::read_to_string("/proc/self/status").unwrap();
    let kb = s
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    ((t[0] * 1_000_000_000 + t[1]) as u64, kb * 1024)
}
#[cfg(windows)]
pub(super) fn usage() -> (u64, u64) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetProcessTimes(p: isize, a: *mut u64, b: *mut u64, k: *mut u64, u: *mut u64) -> i32;
        fn K32GetProcessMemoryInfo(p: isize, c: *mut usize, size: u32) -> i32;
    }
    let (mut a, mut b, mut k, mut u) = (0, 0, 0, 0);
    let mut counters = [0usize; 10];
    // Current process pseudo-handle, four FILETIMEs and PROCESS_MEMORY_COUNTERS.
    unsafe {
        assert_ne!(GetProcessTimes(-1, &mut a, &mut b, &mut k, &mut u), 0);
        assert_ne!(
            K32GetProcessMemoryInfo(
                -1,
                counters.as_mut_ptr(),
                std::mem::size_of_val(&counters) as u32
            ),
            0
        );
    }
    ((k + u) * 100, counters[2] as u64)
}
#[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows)))]
#[test]
#[ignore = "requires stage2 assets and isolated release process"]
fn hot() {
    let dir = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap());
    let b = fs::read(dir.join("base.lyb")).unwrap();
    let l = fs::read(dir.join("language.lym")).unwrap();
    let (lex, mut brain) = paired(&b, &l, [0; 32]).unwrap();
    let calibrated = std::env::var_os("V1_LATENCY_TABLE").is_some();
    if calibrated {
        let table = fs::read(dir.join("latency.lyc")).unwrap();
        brain.calibration = Calibration::parse(
            &table,
            calibration::sha(&table),
            table[8..40].try_into().unwrap(),
        )
        .unwrap();
    }
    let e = CandidateEngine::new(lex, brain, Default::default());
    let long = std::cell::Cell::new(0usize);
    let a = assets();
    let tasks: Vec<_> = include_str!("../../../../dicts/eval-clean-extra.tsv")
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(s, w)| {
            !s.starts_with('#') && s.is_ascii() && w.chars().count() >= 3 && s.len() <= 80
        })
        .take(32)
        .collect();
    let replay = |times: &mut Vec<u64>, mut trace: Option<&mut Vec<String>>| {
        for &(s, _) in &tasks {
            e.clear();
            for j in 1..=s.len() {
                let q = query(&s[..j], &a);
                let start = Instant::now();
                let p = e.offline(&q, true, true);
                times.push(start.elapsed().as_nanos() as u64);
                long.set(
                    long.get()
                        + p.first_window()
                            .iter()
                            .filter(|a| a.quality.route == Route::Pass)
                            .count(),
                );
                if let Some(rows) = &mut trace {
                    rows.push(format!(
                        "{:x}",
                        <sha2::Sha256 as sha2::Digest>::digest(
                            format!("{:?} {:?}", p.first_window().len(), p.items()).as_bytes()
                        )
                    ));
                }
                std::hint::black_box(p);
            }
        }
    };
    if let Some(file) = std::env::var_os("V1_ACTION_TRACE") {
        let mut rows = vec![];
        // Replay both eight-pass legs separately from process CPU timing.
        for _ in 0..16 {
            replay(&mut vec![], Some(&mut rows));
        }
        fs::write(file, rows.join("\n")).unwrap();
        return;
    }
    replay(&mut vec![], None);
    long.set(0);
    let mut times = vec![];
    let start = usage().0;
    for _ in 0..if std::env::var_os("V1_SAMPLES").is_some() {
        8
    } else {
        3
    } {
        replay(&mut times, None);
    }
    let (cpu, rss) = usage();
    times.sort_unstable();
    let pct = |p: usize| times[(times.len() * p).div_ceil(100) - 1];
    assert_eq!(long.get() > 0, calibrated);
    if let Some(file) = std::env::var_os("V1_SAMPLES") {
        fs::write(file, serde_json::to_vec(&times).unwrap()).unwrap();
    }
    metric(
        "hot",
        json!({"calibrated":calibrated,"passes":long.get(),"keys":times.len(),"p50_ns":pct(50),"p95_ns":pct(95),"p99_ns":pct(99),"cpu_ns":(cpu-start)/times.len() as u64,"rss":rss}),
    );
}

#[test]
#[ignore = "requires GPU-kit artifacts"]
fn stage5_bundle() {
    use brain_neural::{Bundle, NeuralBrain};
    use calibration::sha;
    let dir = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap());
    let read = |name: &str| fs::read(dir.join(name)).unwrap();
    let model = read("out/shared_brain.lyn1");
    let table = read("out/calibration_table.bin");
    let section28 = read("out/section28_probe.bin");
    let probes: Vec<brain_neural::Probe> = serde_json::from_slice(&read("probes.json")).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&read("out/brain_manifest.json")).unwrap();
    let digest = |s: &str| {
        let h = manifest["digests"][s].as_str().unwrap();
        std::array::from_fn(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
    };
    let b = Bundle {
        model: &model,
        table: &table,
        section28: &section28,
        vocab: &read("vocab.bin"),
        probes: &probes,
        model_sha: digest("shared_brain_lyn1_sha256"),
        probe_sha: digest("section28_probe_sha256"),
        table_sha: sha(&table),
        calibration: digest("calibration_sha256"),
    };
    let cal = Calibration::parse(&table, b.table_sha, b.calibration).unwrap();
    assert!(!cal.thresholds().is_empty());
    let key = cal.thresholds()[0].bucket;
    let mut baseline = stat();
    baseline.calibration = cal;
    let assets = assets();
    let q = query("nihao", &assets);
    let terminal = Terminal {
        text: "你好".into(),
        bucket: key,
        complete: true,
        continuable: true,
        state: StateRef(0),
        cut: q.cursor,
    };
    let mut f = Finish {
        terminal: 0,
        estimate: None,
        reason: Reason::Missing,
    };
    let mut cache = EncodeCache(vec![]);
    baseline.finish_batch(
        &baseline.prepare(&q, &mut cache),
        std::slice::from_ref(&terminal),
        std::slice::from_mut(&mut f),
    );
    assert!(f.estimate.is_some_and(|e| e.good_bp() < 9500));
    f.estimate = None;
    let net = NeuralBrain::load_bundle(baseline, b)
        .map_err(|e| e.0)
        .unwrap();
    net.finish_batch(
        &net.prepare(&q, &mut cache),
        &[terminal],
        std::slice::from_mut(&mut f),
    );
    assert!(f.estimate.is_some_and(|e| e.calibration == b.calibration));
    let e = CandidateEngine::new(
        Lexicon::small(&[("ni", "你"), ("hao", "好")]),
        net,
        Settings::default(),
    );
    let p = e.offline(&q, false, true);
    assert!(p.items().iter().any(|x| &*x.display == "你好"));
    for i in [0, 24, 32, 64, 96, 128 + 56, model.len() - 4] {
        let mut bad = model.clone();
        bad[i] ^= 128;
        if i == model.len() - 4 {
            bad[i..].copy_from_slice(&f32::NAN.to_le_bytes())
        }
        let (_, fallback) = NeuralBrain::load_bundle(
            stat(),
            Bundle {
                model: &bad,
                model_sha: sha(&bad),
                ..b
            },
        )
        .err()
        .unwrap();
        assert!(fallback.calibration.validated.is_empty());
    }
    assert!(
        NeuralBrain::load_bundle(
            stat(),
            Bundle {
                model_sha: [0; 32],
                ..b
            }
        )
        .is_err()
    );
    assert!(
        NeuralBrain::load_bundle(
            stat(),
            Bundle {
                section28: &[],
                ..b
            }
        )
        .is_err()
    );
    println!(
        "LYN1 golden=4 edge=36 quality=12 LYC1 buckets={} solver=你好",
        (table.len() - 60) / 20
    );
}
#[test]
fn stage5_profile() {
    use profile::{
        LanguageTag, ManualKind, ManualRecord, PrivacyState, ProfileScope, ProfileWriter,
    };
    let a = assets();
    let mut q = query("aaa", &a);
    q.grant.personal = true;
    q.stamp.grant = q.grant;
    let mut writer = ProfileWriter::new(&q.stamp);
    let mut add = |key: &str, text: &str, kind: ManualKind| {
        writer
            .upsert_manual(ManualRecord {
                canonical_key: key.into(),
                canonical_text: text.into(),
                language: if text.is_ascii() {
                    LanguageTag::English
                } else {
                    LanguageTag::Chinese
                },
                layout: None,
                scope: ProfileScope::Global,
                kind,
                stable_order: 0,
                deletion_epoch: Epoch(0),
            })
            .unwrap();
    };
    add("a'a'a", "甲乙丙", ManualKind::Pin { order: 1 });
    add("aaa", "手工绑定", ManualKind::Binding);
    add("aaa", "垃圾垃圾", ManualKind::Phrase);
    add("a'a'a", "甲甲甲", ManualKind::Phrase);
    add("a", "甲", ManualKind::Demote { strength: 65535 });
    add("a'ba", "甲吧", ManualKind::Phrase);
    add("xy", "Xy", ManualKind::Phrase);
    q.stamp.profile_revision = writer.revision();
    let e = CandidateEngine::new(
        Lexicon::small(&[("a", "甲乙"), ("ba", "吧")]),
        stat(),
        Default::default(),
    );
    for privacy in [
        PrivacyState::Unknown,
        PrivacyState::Private,
        PrivacyState::Normal,
    ] {
        let mut query = q.clone();
        if privacy == PrivacyState::Normal {
            query.grant.personal = false;
            query.stamp.grant = query.grant
        }
        let snap = writer.project(ProfileScope::Global, query.grant, privacy);
        let page = e.solve_snapshot(query, &snap, 0);
        assert!(page.items().iter().all(|x| visible(&x.display) <= 2));
    }
    assert_eq!(writer.storage_probes(), 0);
    let snap = writer.project(ProfileScope::Global, q.grant, PrivacyState::Normal);
    let page = e.solve_snapshot(q.clone(), &snap, 0);
    assert_eq!(&*page.first_window()[0].display, "甲乙丙");
    assert!(page.first_window().iter().any(|x| &*x.display == "手工绑定"
        && x.quality.route == Route::Explicit
        && !x.flags.automatic));
    assert!(
        page.items()
            .iter()
            .all(|x| visible(&x.display) <= 2 || x.quality.route == Route::Explicit)
    );
    for (raw, text) in [("xY", "Xy"), ("aba", "甲吧"), ("a", "乙")] {
        let mut sub = query(raw, &a);
        sub.grant = q.grant;
        sub.stamp.grant = q.grant;
        sub.stamp.profile_revision = writer.revision();
        let page = e.solve_snapshot(sub, &snap, 0);
        assert!(page.first_window().iter().any(|x| &*x.display == text));
        if raw == "a" {
            assert_eq!(&*page.items()[0].display, "乙");
            assert_eq!(page.items()[0].score - page.items()[1].score, 1024)
        }
    }
}

pub(super) fn select_checked(p: &FrozenPage, index: usize, rest: &str) {
    let act = &p.first_window()[index];
    let mut session = Session::new(p.stamp().clone()).unwrap();
    session.install(p.clone()).unwrap();
    let mut dispatcher = Dispatcher::default();
    let ticket = session.ticket(index).unwrap();
    dispatcher
        .enqueue(
            &session,
            Event {
                request: RequestId(1),
                origin: Origin::Keyboard,
                vk: 49 + index as u16,
                scan: 2,
                modifiers: 0,
                repeat: 1,
                intent: Intent::Select(ticket),
            },
        )
        .unwrap();
    let Effects::Write(batch) = dispatcher.next(&mut session).unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(batch.outputs(), std::slice::from_ref(&act.display));
    let grant = session.stamp().grant;
    verify(
        &mut session,
        HostResult::Applied(batch.expected().clone()),
        grant,
    )
    .unwrap();
    assert_eq!(&*session.stamp().raw, act.rest(rest).unwrap());
}

#[test]
fn margin_needs_a_distinct_competitor_and_no_context() {
    let mut b = stat();
    b.calibration.validated.insert(BucketId(320), [10000, 0, 0]);
    let e = CandidateEngine::new(
        Lexicon::small(&[("a", "甲"), ("a", "乙")]),
        b,
        Default::default(),
    );
    let a = assets();
    let mut q = query("aaa", &a);
    let page = e.offline(&q, false, false);
    let mut pair: Vec<_> = page
        .items()
        .iter()
        .filter(|x| x.quality.estimate.is_some() && visible(&x.display) == 3)
        .take(2)
        .cloned()
        .collect();
    assert_eq!(pair.len(), 2);
    pair[0].score = 2048;
    pair[1].score = 0;
    let mut duplicate = [pair[0].clone(), pair[0].clone()];
    duplicate[1].score = 0;
    restrict_margin(&q, &mut duplicate, &Calibration::default());
    assert!(duplicate.iter().all(|x| x.quality.estimate.is_none()));
    let mut close = pair.clone();
    close[0].score -= 1;
    restrict_margin(&q, &mut close, &Calibration::default());
    assert!(close.iter().all(|x| x.quality.estimate.is_none()));
    let mut strong = pair.clone();
    strong[0].score = 4096;
    restrict_margin(&q, &mut strong, &Calibration::default());
    assert!(
        strong[0].quality.estimate.is_none(),
        "no weaker-bucket fallback"
    );
    let mut calibration = Calibration::default();
    calibration.validated.insert(BucketId(832), [160, 0, 0]);
    restrict_margin(&q, &mut strong, &calibration);
    assert_eq!(strong[0].quality.estimate.unwrap().bucket, BucketId(832));
    assert!(strong[1].quality.estimate.is_none());
    // An eligible winner lives only on its margin ladder: without a fitted
    // cell it stays unestimated instead of inheriting an ordinary bucket.
    restrict_margin(&q, &mut pair, &Calibration::default());
    assert!(pair[0].quality.estimate.is_none());
    assert!(pair[1].quality.estimate.is_none());
    // A tail cell fitted at level 8 (margin >= 4096) admits margin 4096 and
    // never reaches down to margin 2048.
    let mut high = Calibration::default();
    high.validated.insert(BucketId(832 | 8 << 13), [160, 0, 0]);
    restrict_margin(&q, &mut pair, &high);
    assert!(pair[0].quality.estimate.is_none(), "no upward borrowing");
    let mut strong = pair.clone();
    strong[0].score = 4096;
    restrict_margin(&q, &mut strong, &high);
    assert_eq!(
        strong[0].quality.estimate.unwrap().bucket,
        BucketId(832 | 8 << 13)
    );
    restrict_margin(&q, &mut pair, &calibration);
    assert!(pair[0].quality.estimate.is_some());
    assert!(pair[1].quality.estimate.is_none());
    q.context.left = "前文";
    restrict_margin(&q, &mut pair, &calibration);
    assert!(pair[0].quality.estimate.is_none());
}

#[test]
fn non_continuable_prefix_pays_suffix_cost() {
    let lex = Lexicon::small(&[("wo", "我"), ("zui", "最"), ("za", "在"), ("jin", "近")]);
    let e = CandidateEngine::new(lex, stat(), Default::default());
    let a = assets();
    // "woz" splits "zui" and leaves unparseable "uijin". It must still pay for
    // the remaining keys and rank strictly below valid continuable "wozui" and
    // the complete write "wozuijin".
    let raw = "wozuijin";
    let q = query(raw, &a);
    let open = e.offline(&q, false, false);
    assert_eq!(&*open.first_window()[0].display, "我最近");
    assert_eq!(open.first_window()[0].rest(raw), Some(""));
    let gated = e.offline(&q, false, true);
    assert_eq!(&*gated.first_window()[0].display, "我最");
    assert_eq!(gated.first_window()[0].rest(raw), Some("jin"));
}

pub(super) fn asset_file(
    magic: &[u8; 4],
    version: u32,
    first: u32,
    sections: &[(u32, &[u8])],
) -> Vec<u8> {
    let mut bytes = vec![0; 112 + sections.len() * 32];
    bytes[..4].copy_from_slice(magic);
    bytes[4..8].copy_from_slice(&version.to_le_bytes());
    bytes[8..12].copy_from_slice(&0x01020304u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&(sections.len() as u32).to_le_bytes());
    bytes[104..108].copy_from_slice(&512u32.to_le_bytes());
    for (i, &(stride, data)) in sections.iter().enumerate() {
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        let offset = bytes.len() as u64;
        let d = &mut bytes[112 + i * 32..][..32];
        d[0..4].copy_from_slice(&(first + i as u32).to_le_bytes());
        d[4..8].copy_from_slice(&1u32.to_le_bytes());
        d[8..16].copy_from_slice(&offset.to_le_bytes());
        d[16..24].copy_from_slice(&(data.len() as u64).to_le_bytes());
        d[24..28].copy_from_slice(&(data.len() as u32 / stride.max(1)).to_le_bytes());
        d[28..32].copy_from_slice(&stride.to_le_bytes());
        bytes.extend_from_slice(data);
    }
    let len = bytes.len() as u64;
    bytes[16..24].copy_from_slice(&len.to_le_bytes());
    bytes
}

/// Build the smallest dictionary and statistical model needed to exercise
/// both the indexed initial lookup and the batched LM traversal.
pub(super) fn tiny_assets(prior: u8) -> (Vec<u8>, Vec<u8>) {
    let c = '哈' as u32;
    // The second surface has two regular readings. Only hhh is shared.
    let other = '蛤' as u32;
    let ha = 1 | (3 << 16);
    let ge = 2 | (3 << 16);
    let reading = [c, ha, other, ha, other, ge].map(u32::to_le_bytes).concat();
    let metadata = 1 | (u16::from(prior) << 8);
    let keys = [2, metadata, 1, 1, 1, metadata, 1, 1, 2]
        .map(u16::to_le_bytes)
        .concat();
    let base = asset_file(
        b"LYB1",
        0x10001,
        1,
        &[
            (0, "哈哈哈哈哈蛤".as_bytes()),
            (4, &[0, 9, 18].map(u32::to_le_bytes).concat()),
            (8, &[c, c, other, other].map(u32::to_le_bytes).concat()),
            (8, b"ha\0\0\0\0\0\0ge\0\0\0\0\0\0"),
            (8, &reading),
            (8, &reading),
            (
                0,
                include_bytes!("../../../../extensions/shuangpin/layouts.json"),
            ),
            (0, &keys),
            (1, &[60, 255]),
            (16, &[3, c, 0, 2].map(u32::to_le_bytes).concat()),
            (4, &[]),
            (16, &[]),
            (6, &[]),
            (
                8,
                &[
                    0,
                    b'h' as u16,
                    1,
                    0,
                    1,
                    b'a' as u16,
                    2,
                    1,
                    0,
                    b'g' as u16,
                    3,
                    0,
                    3,
                    b'e' as u16,
                    4,
                    2,
                ]
                .map(u16::to_le_bytes)
                .concat(),
            ),
        ],
    );
    // Only 笑 → 哈 has a conditional score. Other tokens use the floor.
    let mut shards = 1u32.to_le_bytes().repeat(65537);
    shards[..4].fill(0);
    for slot in shards[('笑' as usize + 1) * 4..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
    {
        slot.copy_from_slice(&2u32.to_le_bytes());
    }
    let lm = asset_file(
        b"LYM1",
        1,
        21,
        &[
            (4, &shards),
            (
                12,
                &[0, 0, 0, 0, 0, 0, 0, 0, 1u32]
                    .map(u32::to_le_bytes)
                    .concat(),
            ),
            (2, &(c as u16).to_le_bytes()),
            (1, &[1]),
            (2, &(-10240i16).to_le_bytes().repeat(65536)),
            (2, &[0, 1, 2, 3, 4, 5].map(u16::to_le_bytes).concat()),
            (2, &[]),
        ],
    );
    (base, lm)
}

#[test]
fn surface_lookup_uses_text_independently_of_readings() {
    let (bytes, _) = tiny_assets(100);
    let base = lueying_dict::v1::ReadingIndex::parse(&bytes).unwrap();
    assert!(base.contains_surface("哈哈哈"));
    assert!(base.contains_surface("哈哈蛤"));
    assert!(!base.contains_surface("哈蛤哈"));
    assert!(!base.contains_surface("哈哈"));
    assert!(!base.contains_surface(""));
}

#[test]
fn initial_frequency_floor_preserves_alternate_readings_and_full_spellings() {
    let floor = solver::policy::V1Policy::INITIAL_PRIOR as u8;
    let assets = assets();
    for prior in [floor - 1, floor, floor + 10] {
        let (base, lm) = tiny_assets(prior);
        let engine = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        for (raw, expected) in [
            ("hhh", prior >= floor + 10),
            ("hhg", prior >= floor),
            ("hahaha", true),
            ("ha'ha'ha", true),
            ("hahage", true),
        ] {
            let q = query(raw, &assets);
            let page = engine.offline(&q, true, true);
            assert_eq!(page, engine.cold_check(&q));
            assert_eq!(
                page.items()
                    .iter()
                    .any(|a| a.trusted_lexical_long() && &*a.display == "哈哈蛤"),
                expected,
                "{raw} at {prior}"
            );
        }
    }
}

#[test]
fn only_authorized_history_can_resolve_a_crowded_key() {
    let assets = assets();
    for prior in [99, 100, 110] {
        let (base, lm) = tiny_assets(prior);
        let engine = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        for (left, allowed) in [("", true), ("笑", true), ("笑。", true), ("笑", false)] {
            let mut q = query("hhh", &assets);
            q.context.left = left;
            q.grant.context = allowed;
            q.stamp.grant = q.grant;
            let page = engine.offline(&q, true, true);
            assert_eq!(page, engine.cold_check(&q));
            let expected = prior >= 110 || prior >= 100 && allowed && left == "笑";
            assert_eq!(
                page.items().iter().any(Action::trusted_lexical_long),
                expected,
                "{prior} {left} {allowed}"
            );
        }
    }
}

#[test]
fn cold_check_matches_long_dictionary_real_search() {
    let (base, lm) = tiny_assets(200);
    let engine = CandidateEngine::new(
        Lexicon::load(&base).unwrap(),
        StatBrain::load(&lm).unwrap(),
        Default::default(),
    );
    let assets = assets();
    for (raw, expected) in [
        ("hhhh", None),
        ("hhh", Some("")),
        ("hahaha", Some("")),
        ("hahahaha", Some("ha")),
    ] {
        let q = query(raw, &assets);
        let page = engine.offline(&q, false, true);
        assert_eq!(page, engine.cold_check(&q), "{raw}");
        assert_eq!(
            page.items()
                .iter()
                .find(|a| a.trusted_lexical_long())
                .and_then(|a| a.rest(raw)),
            expected,
            "{raw}"
        );
    }
}

#[test]
#[ignore = "requires stage2 assets"]
fn cold_check_matches_installed_dictionary() {
    let path = std::path::PathBuf::from(std::env::var("V1_ASSETS").unwrap());
    let bytes = fs::read(path.join("base.lyb")).unwrap();
    let lm = fs::read(path.join("language.lym")).unwrap();
    let lex = Lexicon::load(&bytes).unwrap();
    let engine = CandidateEngine::new(lex, StatBrain::load(&lm).unwrap(), Default::default());
    let assets = assets();
    for raw in ["btey", "jjwh", "wczh", "zgsh", "der", "shenghuo"] {
        let q = query(raw, &assets);
        assert_eq!(
            engine.offline(&q, false, true),
            engine.cold_check(&q),
            "{raw}"
        );
    }
}
