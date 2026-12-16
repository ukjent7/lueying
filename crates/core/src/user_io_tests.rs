//! 导入导出的测试:往返逐位相等,坏行跳过,已有记录按较新的那份合并。

use lueying_dict::syllables::FUZZY_GROUPS;

use crate::UserDict;
use crate::user::set_sim_now;

const DAY: u64 = 86_400;
const T0: u64 = 1_800_000_000;

#[test]
fn round_trip_is_lossless() {
    set_sim_now(T0);
    let mut user = UserDict::new();
    user.learn("ni'hao", "你好");
    user.learn("ni'hao", "你好");
    user.mispick("ni'hao", "你好");
    user.learn("ni'hao", "你好");
    user.learn("ni'hao", "泥好");
    set_sim_now(T0 + 9 * DAY);
    user.learn("ni'hao", "你好");
    user.learn_transitions(Some("你好"), &["世界".to_string()]);
    user.learn_raw("nihao", "你好", "");
    user.learn_raw("nihao", "泥好", "");
    user.learn_groups(1, "");
    user.learn_literal("rq", "!date");
    user.pin("ni", "你");
    user.learn_english("GitHub");
    user.learn_english("GitHub");
    user.learn_english("Vite");
    let text = user.export();
    let mut again = UserDict::new();
    again.import(&text);
    assert_eq!(again.export(), text);
    assert_eq!(again.english_entry("GITHUB"), user.english_entry("github"));
    set_sim_now(0);
}

#[test]
fn bad_lines_are_skipped() {
    let mut user = UserDict::new();
    user.import(
        "w\tni\t你\tx\t1\t1\t0\nt\t你\t\t1\t1\t1\nold\t你\t3\t10\nw\tni\t你\t2\t1\t100\t0\n",
    );
    let text = user.export();
    assert_eq!(text, "w\tni\t你\t2\t1\t100\t0\n");
}

#[test]
fn existing_records_take_the_more_recent_one() {
    let mut user = UserDict::new();
    user.import("w\tni\t你\t5\t2.5\t200\t0\n");
    user.import("w\tni\t你\t3\t9\t100\t0\n");
    assert_eq!(user.export(), "w\tni\t你\t5\t2.5\t200\t0\n");
}

#[test]
fn group_lines_keep_known_groups_only() {
    let mut user = UserDict::new();
    user.import(&format!("g\t{}\t2\t10\ng\tnope\t2\t10\n", FUZZY_GROUPS[0]));
    assert_eq!(user.export(), format!("g\t{}\t2\t10\n", FUZZY_GROUPS[0]));
}

#[test]
fn correction_evidence_round_trips_and_reset_clears_it() {
    set_sim_now(T0);
    let mut user = UserDict::new();
    user.learn("ni'hao", "你好");
    user.correction("ni'hao", "你好");
    assert!(user.level("ni'hao", "你好") > 0.0);
    assert!(!user.promoted("ni'hao", "你好"));
    let text = user.export();
    assert!(text.contains("x\tni'hao\t你好\t1\t"), "{text}");
    let mut again = UserDict::new();
    again.import(&text);
    assert_eq!(again.export(), text);
    assert!(!again.promoted("ni'hao", "你好"));
    again.learn("ni'hao", "你好");
    again.correction("ni'hao", "你好");
    assert!(again.promoted("ni'hao", "你好"));
    again.reset();
    assert!(again.is_empty());
    assert_eq!(again.export(), "");
    set_sim_now(0);
}

#[test]
fn old_profiles_keep_pinyin_and_do_not_import_latin_as_english() {
    let mut user = UserDict::new();
    let old = "w\tni\t你\t2\t1\t100\t0\nx\tni\t你\t1\t100\n\
                w\twei\twei\t1\t1\t100\t0\nr\tni\t你\t2\t1\t100\n\
                t\t你\t好\t2\t1\t100\np\tni\t你\n";
    user.import(old);
    assert_eq!(user.export(), old);
    assert!(user.english_matches_prefix("we").is_empty());
    assert_eq!(user.pinned("ni"), Some("你"));
}

#[test]
fn mispick_withdraws_the_correction() {
    set_sim_now(T0);
    let mut user = UserDict::new();
    user.learn("ni'hao", "你好");
    user.correction("ni'hao", "你好");
    user.mispick("ni'hao", "你好");
    assert_eq!(user.level("ni'hao", "你好"), 0.0, "误选后纠正证据应撤回");
    set_sim_now(0);
}

#[test]
fn correction_half_life_decays() {
    set_sim_now(T0);
    let mut user = UserDict::new();
    user.learn("ni'hao", "你好");
    user.correction("ni'hao", "你好");
    set_sim_now(T0 + 42 * DAY);
    assert_eq!(user.level("ni'hao", "你好"), 0.5);
    set_sim_now(0);
}

// ---------------------------------------------------------------------------
// 旧词库档案迁移兼容(T18)
// ---------------------------------------------------------------------------

/// 老解析器只认五类记录,列数固定。
///
/// 用它模拟「上一版设置窗/引擎」:升级前导出的档案必须仍然全行可读;
/// 反过来,导出里若出现新列(`x`/`f`/`e`、`r`/`g` 的左邻列),老解析器
/// 会整行跳过 —— 所以老档案迁移不能依赖这些新列。
fn old_parser_accepts(text: &str) -> bool {
    text.lines().all(|line| {
        matches!(
            line.split('\t').collect::<Vec<_>>().as_slice(),
            ["w", _, _, _, _, _, _]
                | ["r", _, _, _, _, _]
                | ["t", _, _, _, _, _]
                | ["g", _, _, _]
                | ["p", _, _]
        )
    })
}

/// 老档案:五类记录、无 `x`/`f`/`e`,`r` 与 `g` 都没有左邻列。
#[test]
fn old_five_kind_archive_round_trips_verbatim() {
    let group = FUZZY_GROUPS[0];
    let old = format!(
        "w\tni\t你\t2\t1\t100\t0\n\
         r\tni\t你\t2\t1\t100\n\
         t\t你\t好\t2\t1\t100\n\
         g\t{group}\t2\t10\n\
         p\tni\t你\n"
    );
    let mut user = UserDict::new();
    user.import(&old);
    assert_eq!(user.pinned("ni"), Some("你"));
    assert!(user.english_matches_prefix("ni").is_empty());
    // 导出与老档案逐字相等:没有偷偷补列。
    assert_eq!(user.export(), old);
    assert!(
        old_parser_accepts(&user.export()),
        "老解析器必须还能读:{}",
        user.export()
    );
    // 新解析器再读一遍仍稳定。
    let mut again = UserDict::new();
    again.import(&user.export());
    assert_eq!(again.export(), user.export());
}

/// 老 `g` 与老 `r` 没有左邻列:导入后作用域为空,不报错也不补造。
#[test]
fn old_records_without_left_neighbors_keep_empty_scope() {
    let group = FUZZY_GROUPS[0];
    let mut user = UserDict::new();
    user.import(&format!("r\tnihao\t你好\t2\t1\t100\ng\t{group}\t2\t10\n"));
    let text = user.export();
    // 没有作用域就不写最后一列,导出仍是 6 列 `r` 与 4 列 `g`。
    assert_eq!(
        text,
        format!("r\tnihao\t你好\t2\t1\t100\ng\t{group}\t2\t10\n")
    );
    assert!(old_parser_accepts(&text));
}

/// CRLF 行尾的旧档案要按行导入,不把 `\r` 留在字段里。
#[test]
fn crlf_archives_import_line_by_line() {
    let mut user = UserDict::new();
    user.import(
        "w\tni\t你\t2\t1\t100\t0\r\n\
         r\tni\t你\t2\t1\t100\r\n\
         t\t你\t好\t2\t1\t100\r\n\
         p\tni\t你\r\n",
    );
    assert_eq!(
        user.export(),
        "w\tni\t你\t2\t1\t100\t0\n\
         r\tni\t你\t2\t1\t100\n\
         t\t你\t好\t2\t1\t100\n\
         p\tni\t你\n"
    );
}

/// 坏行整行跳过,不连累同一份档案里的好行。
#[test]
fn malformed_archive_lines_are_skipped() {
    let mut user = UserDict::new();
    user.import(
        "w\tni\t你\t2\t1\t100\t0\n\
         w\tni\t泥\tx\t1\t100\t0\n\
         x\tni\t你\t0\t100\n\
         x\tmissing\t你\t1\t100\n\
         f\tni\t你\t9\t99\t上午\n\
         r\t\t你\t2\t1\t100\n\
         t\t你\t好\t2\t1\n\
         g\tnope\t2\t10\n\
         a\trq\t!date\tx\t1\n\
         p\t\t你\n\
         e\tGitHub\tGitHub\t2\t1\t100\n\
         e\tgithub\tGitHub\t3\t4\t100\n\
         nonsense\n",
    );
    assert_eq!(user.export(), "w\tni\t你\t2\t1\t100\t0\n");
}

/// 同一条记录重复导入时取较新的那份,不累加也不回退。
#[test]
fn repeated_records_take_the_more_recent_one() {
    let group = FUZZY_GROUPS[0];
    let mut user = UserDict::new();
    user.import(&format!(
        "w\tni\t你\t5\t2.5\t200\t0\n\
         r\tni\t你\t5\t2.5\t200\n\
         t\t你\t好\t5\t2.5\t200\n\
         g\t{group}\t5\t200\n\
         a\trq\t!date\t5\t200\n\
         e\tgithub\tGitHub\t5\t1\t200\n"
    ));
    // 更旧的一份:全部字段都更小,一条都不该覆盖。
    user.import(&format!(
        "w\tni\t你\t1\t1\t100\t0\n\
         r\tni\t你\t1\t1\t100\n\
         t\t你\t好\t1\t1\t100\n\
         g\t{group}\t1\t100\n\
         a\trq\t!date\t1\t100\n\
         e\tgithub\tGitHub\t1\t1\t100\n"
    ));
    let text = user.export();
    assert!(text.contains("w\tni\t你\t5\t2.5\t200\t0\n"), "{text}");
    assert!(text.contains("r\tni\t你\t5\t2.5\t200\n"), "{text}");
    assert!(text.contains("t\t你\t好\t5\t2.5\t200\n"), "{text}");
    assert!(text.contains(&format!("g\t{group}\t5\t200\n")), "{text}");
    assert!(text.contains("a\trq\t!date\t5\t200\n"), "{text}");
    assert!(text.contains("e\tgithub\tGitHub\t5\t1\t200\n"), "{text}");
    assert_eq!(
        user.english_entry("GITHUB").map(|entry| entry.uses),
        Some(5)
    );

    // 更新的一份:只按较新记录替换。
    user.import("w\tni\t你\t3\t1\t300\t0\nr\tni\t你\t3\t1\t300\n");
    let text = user.export();
    assert!(text.contains("w\tni\t你\t3\t1\t300\t0\n"), "{text}");
    assert!(text.contains("r\tni\t你\t3\t1\t300\n"), "{text}");
}

/// 新档案(含 `x`/`f`/`e` 与左邻列)导出后,新解析器稳定回读;
/// 老解析器只跳过它不认识的行,不影响自己认识的行。
#[test]
fn new_export_is_stable_and_old_parser_keeps_known_lines() {
    set_sim_now(T0);
    let mut user = UserDict::new();
    user.learn("ni'hao", "你好");
    user.correction("ni'hao", "你好");
    user.learn_raw("nihao", "你好", "");
    // 老形态 `g`(无左邻列)由旧档案原样并入,老解析器也认识。
    user.import(&format!("g\t{}\t2\t10\n", FUZZY_GROUPS[0]));
    user.learn_english("GitHub");
    let text = user.export();
    assert!(text.contains("x\tni'hao\t你好\t1\t"), "{text}");
    assert!(text.contains("e\tgithub\tGitHub\t"), "{text}");

    let mut again = UserDict::new();
    again.import(&text);
    assert_eq!(again.export(), text, "新解析器必须稳定回读");

    // 老解析器认识的 `w` / `g` / `p` 行仍然可读。
    let known: Vec<&str> = text
        .lines()
        .filter(|line| old_parser_accepts(line))
        .collect();
    assert!(known.iter().any(|line| line.starts_with("w\tni'hao\t")));
    assert!(known.iter().any(|line| line.starts_with("g\t")));
    // 老解析器读不懂的新行只有 `x` / `e` / 带左邻的 `r`。
    let unknown: Vec<&str> = text
        .lines()
        .filter(|line| !old_parser_accepts(line))
        .collect();
    assert!(
        unknown.iter().all(|line| line.starts_with("x\t")
            || line.starts_with("e\t")
            || line.starts_with("r\t")),
        "{unknown:?}"
    );
    set_sim_now(0);
}
